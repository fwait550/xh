//! Google Interactions (`interactions:createPerUserQuota`) protocol:
//! stateless request encoding plus SSE and complete-response decoding.
//! Tool calls stay buffered until a valid terminal `interaction.completed` event.
use super::{
    message::{Call, Message, Part, Tool},
    stream::{CALL_TOO_LARGE, MAX_CALLS, MAX_WRITE_ARGUMENTS, Output},
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

const INVALID: &str = "Invalid model response";
const INVALID_CALL: &str = "Invalid model tool call";
const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

pub(super) fn encode(
    model: &str,
    messages: &[Message],
    tools: &[Tool],
    max: Option<u64>,
    send_choice: bool,
) -> Result<Value, &'static str> {
    let mut system = Vec::new();
    let mut steps = Vec::new();
    for message in messages {
        match message {
            Message::System(text) if !text.is_empty() => system.push(text.as_str()),
            Message::System(_) => {}
            Message::User(parts) => {
                let content: Vec<Value> = parts
                    .iter()
                    .map(|part| match part {
                        Part::Text(text) => json!({"type": "text", "text": text}),
                        Part::Image { mime, data } => {
                            json!({"type": "image", "mime_type": mime, "data": data})
                        }
                    })
                    .collect();
                if content.is_empty() {
                    return Err("Empty user message");
                }
                let mut step = json!({"type": "user_input"});
                step["content"] = Value::Array(content);
                steps.push(step);
            }
            Message::Assistant {
                text,
                calls,
                replay,
            } => {
                if let Some(replay) = replay {
                    let Value::Array(items) = replay else {
                        return Err("Invalid assistant replay");
                    };
                    if items.is_empty() || !items.iter().all(valid_replay_step) {
                        return Err("Invalid assistant replay");
                    }
                    steps.extend(items.iter().cloned());
                } else {
                    if text.is_empty() && calls.is_empty() {
                        return Err("Empty model message");
                    }
                    if !text.is_empty() {
                        steps.push(json!({
                            "type": "model_output",
                            "content": [{"type": "text", "text": text}],
                        }));
                    }
                    if !calls.is_empty() {
                        steps.push(json!({
                            "type": "thought",
                            "signature": SKIP_THOUGHT_SIGNATURE,
                        }));
                        for call in calls {
                            let args = parse_call_arguments(&call.arguments)?;
                            steps.push(json!({
                                "type": "function_call",
                                "id": call.id,
                                "name": call.name,
                                "arguments": args,
                            }));
                        }
                    }
                }
            }
            Message::Tool {
                id,
                name,
                content,
                is_error,
            } => {
                let mut step = json!({
                    "type": "function_result",
                    "call_id": id,
                    "name": name,
                    "result": content,
                });
                if *is_error {
                    step["is_error"] = json!(true);
                }
                steps.push(step);
            }
        }
    }
    if let Some(max) = max
        && (max == 0 || max > i64::MAX as u64)
    {
        return Err("Invalid output token limit");
    }
    let mut body = json!({
        "model": model,
        "store": false,
        "stream": true,
    });
    body["input"] = Value::Array(steps);
    if !system.is_empty() {
        body["system_instruction"] = json!(system.join("\n\n"));
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    })
                })
                .collect(),
        );
    }
    let mut generation_config = Map::new();
    if let Some(max) = max {
        generation_config.insert("max_output_tokens".into(), json!(max));
    }
    if !tools.is_empty() && send_choice {
        generation_config.insert("tool_choice".into(), json!("auto"));
    }
    if !generation_config.is_empty() {
        body["generation_config"] = Value::Object(generation_config);
    }
    Ok(body)
}

fn parse_call_arguments(raw: &str) -> Result<Value, &'static str> {
    if raw.is_empty() {
        return Ok(json!({}));
    }
    let args: Value = serde_json::from_str(raw).map_err(|_| INVALID_CALL)?;
    if !args.is_object() {
        return Err(INVALID_CALL);
    }
    Ok(args)
}

fn valid_text_blocks(value: &Value) -> bool {
    value.as_array().is_some_and(|items| {
        !items.is_empty()
            && items.iter().all(|item| {
                item.as_object().is_some_and(|obj| {
                    obj.get("type").and_then(Value::as_str) == Some("text")
                        && obj.get("text").is_some_and(Value::is_string)
                })
            })
    })
}

fn valid_replay_step(step: &Value) -> bool {
    let Some(obj) = step.as_object() else {
        return false;
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("thought") => {
            let signature = obj.get("signature");
            let summary = obj.get("summary");
            if signature.is_none() && summary.is_none() {
                return false;
            }
            if signature.is_some_and(|sig| sig.as_str().is_none_or(str::is_empty)) {
                return false;
            }
            if summary.is_some_and(|sum| !valid_text_blocks(sum)) {
                return false;
            }
            true
        }
        Some("model_output") => obj.get("content").is_some_and(valid_text_blocks),
        Some("function_call") => {
            obj.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
                && obj
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| !name.is_empty())
                && obj.get("arguments").is_some_and(Value::is_object)
        }
        _ => false,
    }
}

fn req<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, &'static str> {
    obj.get(key).and_then(Value::as_str).ok_or(INVALID)
}

fn req_non_empty_call<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, &'static str> {
    let value = obj.get(key).and_then(Value::as_str).ok_or(INVALID_CALL)?;
    if value.is_empty() {
        return Err(INVALID_CALL);
    }
    Ok(value)
}

fn opt_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, &'static str> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(INVALID),
    }
}

fn step_index(obj: &Map<String, Value>) -> Result<u64, &'static str> {
    obj.get("index").and_then(Value::as_u64).ok_or(INVALID)
}

fn extract_text_blocks(
    value: Option<&Value>,
    thinking: bool,
    out: &mut Output,
) -> Result<String, &'static str> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(String::new());
    };
    let mut combined = String::new();
    match value {
        Value::String(text) => {
            emit_text(out, text, thinking)?;
            combined.push_str(text);
        }
        Value::Array(items) => {
            for item in items {
                let item = item.as_object().ok_or(INVALID)?;
                if item.get("type").and_then(Value::as_str) == Some("text") {
                    let text = opt_str(item, "text")?;
                    emit_text(out, text, thinking)?;
                    combined.push_str(text);
                }
            }
        }
        _ => return Err(INVALID),
    }
    Ok(combined)
}

fn emit_text(out: &mut Output, text: &str, thinking: bool) -> Result<(), &'static str> {
    if text.is_empty() {
        return Ok(());
    }
    if thinking {
        out.thinking(text)
    } else {
        out.text(text)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepKind {
    Thought,
    ModelOutput,
    FunctionCall,
}

struct Step {
    kind: StepKind,
    text: String,
    signature: String,
    id: String,
    name: String,
    args: String,
}

impl Step {
    fn parse(value: &Value, out: &mut Output) -> Result<Option<Self>, &'static str> {
        let obj = value.as_object().ok_or(INVALID)?;
        match req(obj, "type")? {
            "thought" => {
                let signature = opt_str(obj, "signature")?.to_owned();
                let text = extract_text_blocks(obj.get("summary"), true, out)?;
                Ok(Some(Self {
                    kind: StepKind::Thought,
                    text,
                    signature,
                    id: String::new(),
                    name: String::new(),
                    args: String::new(),
                }))
            }
            "model_output" => {
                let text = extract_text_blocks(obj.get("content"), false, out)?;
                Ok(Some(Self {
                    kind: StepKind::ModelOutput,
                    text,
                    signature: String::new(),
                    id: String::new(),
                    name: String::new(),
                    args: String::new(),
                }))
            }
            "function_call" => {
                let id = req_non_empty_call(obj, "id")?.to_owned();
                let name = req_non_empty_call(obj, "name")?.to_owned();
                let args = match obj.get("arguments") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(raw)) => {
                        if raw.len() > MAX_WRITE_ARGUMENTS {
                            return Err(CALL_TOO_LARGE);
                        }
                        raw.clone()
                    }
                    Some(Value::Object(map)) if map.is_empty() => String::new(),
                    Some(args @ Value::Object(_)) => {
                        let encoded = serde_json::to_string(args).map_err(|_| INVALID_CALL)?;
                        if encoded.len() > MAX_WRITE_ARGUMENTS {
                            return Err(CALL_TOO_LARGE);
                        }
                        encoded
                    }
                    Some(_) => return Err(INVALID_CALL),
                };
                Ok(Some(Self {
                    kind: StepKind::FunctionCall,
                    text: String::new(),
                    signature: String::new(),
                    id,
                    name,
                    args,
                }))
            }
            _ => Ok(None),
        }
    }
}

#[derive(Default)]
pub(super) struct Decoder {
    open: HashMap<u64, Step>,
    completed: BTreeMap<u64, Step>,
    ignored: HashSet<u64>,
    done: bool,
}

impl Decoder {
    pub(super) fn append(
        &mut self,
        event: &Value,
        stream: bool,
        out: &mut Output,
    ) -> Result<(), &'static str> {
        if self.done || out.is_done() {
            return Ok(());
        }
        let obj = event.as_object().ok_or(INVALID)?;
        if obj.get("error").is_some_and(|error| !error.is_null()) {
            return Err("Model provider returned an error");
        }
        if !stream {
            let interaction = obj.get("interaction").unwrap_or(event);
            return self.finish_non_streaming(interaction, out);
        }
        match req(obj, "event_type")? {
            "error" => Err("Model provider returned an error"),
            "step.start" => {
                let index = step_index(obj)?;
                if self.open.contains_key(&index)
                    || self.completed.contains_key(&index)
                    || self.ignored.contains(&index)
                {
                    return Err(INVALID);
                }
                let step = obj.get("step").ok_or(INVALID)?;
                let Some(parsed) = Step::parse(step, out)? else {
                    self.ignored.insert(index);
                    return Ok(());
                };
                if self.open.len().saturating_add(self.completed.len()) >= MAX_CALLS {
                    return Err("Model response exceeded limit");
                }
                self.open.insert(index, parsed);
                Ok(())
            }
            "step.delta" => {
                let index = step_index(obj)?;
                if self.ignored.contains(&index) {
                    return Ok(());
                }
                let step = self.open.get_mut(&index).ok_or(INVALID)?;
                let delta = obj.get("delta").and_then(Value::as_object).ok_or(INVALID)?;
                match (req(delta, "type")?, step.kind) {
                    ("text", StepKind::ModelOutput) => {
                        let text = req(delta, "text")?;
                        out.text(text)?;
                        step.text.push_str(text);
                    }
                    ("thought_summary", StepKind::Thought) => {
                        if let Some(content) = delta.get("content").and_then(Value::as_object)
                            && content.get("type").and_then(Value::as_str) == Some("text")
                            && let Some(text) = content.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            out.thinking(text)?;
                            step.text.push_str(text);
                        }
                    }
                    ("thought_signature", StepKind::Thought) => {
                        step.signature.push_str(opt_str(delta, "signature")?);
                    }
                    ("arguments_delta", StepKind::FunctionCall) => match delta.get("arguments") {
                        None | Some(Value::Null) => {}
                        Some(Value::String(partial)) => {
                            if step.args.len().saturating_add(partial.len()) > MAX_WRITE_ARGUMENTS {
                                return Err(CALL_TOO_LARGE);
                            }
                            step.args.push_str(partial);
                        }
                        Some(_) => return Err(INVALID_CALL),
                    },
                    ("text" | "thought_summary" | "thought_signature" | "arguments_delta", _) => {
                        return Err("Unsupported model content delta");
                    }
                    _ => {}
                }
                Ok(())
            }
            "step.stop" => {
                let index = step_index(obj)?;
                if self.ignored.contains(&index) {
                    return Ok(());
                }
                let mut step = self.open.remove(&index).ok_or(INVALID)?;
                if step.kind == StepKind::FunctionCall && step.args.is_empty() {
                    step.args = "{}".into();
                }
                self.completed.insert(index, step);
                Ok(())
            }
            "interaction.completed" => {
                let interaction = obj.get("interaction").ok_or(INVALID)?;
                self.finish_streaming(interaction, out)
            }
            _ => Ok(()),
        }
    }

    fn finish_streaming(
        &mut self,
        interaction: &Value,
        out: &mut Output,
    ) -> Result<(), &'static str> {
        if !self.open.is_empty() {
            return Err("Model stream ended without a completion marker");
        }
        let interaction_obj = interaction.as_object().ok_or(INVALID)?;
        if self.completed.is_empty()
            && let Some(items) = interaction_steps(interaction_obj)?
        {
            self.ingest_steps(items, out)?;
        }
        self.finalize(interaction_obj, out)
    }

    fn finish_non_streaming(
        &mut self,
        interaction: &Value,
        out: &mut Output,
    ) -> Result<(), &'static str> {
        let interaction_obj = interaction.as_object().ok_or(INVALID)?;
        if interaction_obj
            .get("error")
            .is_some_and(|error| !error.is_null())
        {
            return Err("Model provider returned an error");
        }
        let items = interaction_steps(interaction_obj)?.ok_or(INVALID)?;
        self.ingest_steps(items, out)?;
        self.finalize(interaction_obj, out)
    }

    fn ingest_steps(&mut self, items: &[Value], out: &mut Output) -> Result<(), &'static str> {
        for (i, item) in items.iter().enumerate() {
            let Some(mut step) = Step::parse(item, out)? else {
                continue;
            };
            if self.completed.len() >= MAX_CALLS {
                return Err("Model response exceeded limit");
            }
            if step.kind == StepKind::FunctionCall && step.args.is_empty() {
                step.args = "{}".into();
            }
            self.completed.insert(i as u64, step);
        }
        Ok(())
    }

    fn finalize(
        &mut self,
        interaction: &Map<String, Value>,
        out: &mut Output,
    ) -> Result<(), &'static str> {
        if interaction
            .get("error")
            .is_some_and(|error| !error.is_null())
        {
            return Err("Model provider returned an error");
        }
        let status = interaction.get("status").and_then(Value::as_str);
        match status {
            Some("completed" | "requires_action") => {}
            Some("incomplete") => return Err("Model reached its output limit"),
            _ => return Err("Unsupported or incomplete model response"),
        }
        let mut replay = Vec::new();
        let mut calls = Vec::new();
        for step in std::mem::take(&mut self.completed).into_values() {
            match step.kind {
                StepKind::Thought => {
                    if !step.signature.is_empty() || !step.text.is_empty() {
                        let mut value = json!({"type": "thought"});
                        if !step.signature.is_empty() {
                            value["signature"] = json!(step.signature);
                        }
                        if !step.text.is_empty() {
                            value["summary"] = json!([{"type": "text", "text": step.text}]);
                        }
                        replay.push(value);
                    }
                }
                StepKind::ModelOutput => {
                    if !step.text.is_empty() {
                        replay.push(json!({
                            "type": "model_output",
                            "content": [{"type": "text", "text": step.text}],
                        }));
                    }
                }
                StepKind::FunctionCall => {
                    if step.id.is_empty() || step.name.is_empty() {
                        return Err(INVALID_CALL);
                    }
                    let arguments = if step.args.is_empty() {
                        "{}".to_owned()
                    } else {
                        step.args
                    };
                    let parsed: Value =
                        serde_json::from_str(&arguments).map_err(|_| INVALID_CALL)?;
                    if !parsed.is_object() {
                        return Err(INVALID_CALL);
                    }
                    calls.push(Call {
                        id: step.id.clone(),
                        name: step.name.clone(),
                        arguments,
                    });
                    replay.push(json!({
                        "type": "function_call",
                        "id": step.id,
                        "name": step.name,
                        "arguments": parsed,
                    }));
                }
            }
        }
        if (status == Some("requires_action")) != !calls.is_empty() {
            return Err("Unsupported or incomplete model response");
        }
        if !replay.is_empty() {
            out.replay(Value::Array(replay))?;
        }
        out.admit(calls)?;
        if let Some(usage) = interaction.get("usage") {
            read_usage(usage, out);
        }
        out.done();
        self.done = true;
        Ok(())
    }
}

fn interaction_steps(obj: &Map<String, Value>) -> Result<Option<&[Value]>, &'static str> {
    let field = obj.get("steps").or_else(|| obj.get("outputs"));
    match field {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items.as_slice())),
        Some(_) => Err(INVALID),
    }
}

fn read_usage(usage: &Value, out: &mut Output) {
    let token = |key: &str| {
        usage
            .get(key)
            .and_then(Value::as_u64)
            .filter(|&n| n <= i64::MAX as u64)
    };
    let input = token("total_input_tokens");
    let output_tokens = token("total_output_tokens");
    let thought_tokens = token("total_thought_tokens");
    let output = if output_tokens.is_some() || thought_tokens.is_some() {
        output_tokens
            .unwrap_or(0)
            .checked_add(thought_tokens.unwrap_or(0))
            .filter(|&n| n <= i64::MAX as u64)
    } else {
        None
    };
    let total = token("total_tokens");
    if input.is_some() || output.is_some() || total.is_some() {
        out.usage(input, output, total);
    }
    out.reasoning_usage(thought_tokens);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::stream::{BATCH_TOO_LARGE, MAX_ARGUMENTS};

    fn call(id: &str, name: &str, arguments: &str) -> Call {
        Call {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    fn feed(
        decoder: &mut Decoder,
        out: &mut Output,
        events: impl IntoIterator<Item = Value>,
        stream: bool,
    ) {
        for event in events {
            decoder.append(&event, stream, out).unwrap();
        }
    }

    #[test]
    fn encodes_requests_replay_and_unsigned_function_calls() {
        let messages = [
            Message::System("first".into()),
            Message::System(String::new()),
            Message::System("second".into()),
            Message::User(vec![
                Part::Text("inspect".into()),
                Part::Image {
                    mime: "image/png".into(),
                    data: "aGVsbG8=".into(),
                },
            ]),
            Message::Assistant {
                text: "checking".into(),
                calls: vec![
                    call("fc_1", "read", r#"{"path":"a"}"#),
                    call("fc_2", "glob", ""),
                ],
                replay: None,
            },
            Message::Tool {
                id: "fc_1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
            },
            Message::Tool {
                id: "fc_2".into(),
                name: "glob".into(),
                content: "failed".into(),
                is_error: true,
            },
        ];
        let tools = [Tool {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];
        let body = encode("gemini-3-pro", &messages, &tools, Some(4096), true).unwrap();
        assert_eq!(body["model"], "gemini-3-pro");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["system_instruction"], "first\n\nsecond");
        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "name": "read",
                "description": "Read a file",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}},
            }])
        );
        assert_eq!(
            body["generation_config"],
            json!({"max_output_tokens": 4096, "tool_choice": "auto"})
        );
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 7);
        assert_eq!(
            input[0],
            json!({
                "type": "user_input",
                "content": [
                    {"type": "text", "text": "inspect"},
                    {"type": "image", "mime_type": "image/png", "data": "aGVsbG8="},
                ],
            })
        );
        assert_eq!(
            input[1],
            json!({"type": "model_output", "content": [{"type": "text", "text": "checking"}]})
        );
        assert_eq!(
            input[2],
            json!({"type": "thought", "signature": SKIP_THOUGHT_SIGNATURE})
        );
        assert_eq!(
            input[3],
            json!({"type": "function_call", "id": "fc_1", "name": "read", "arguments": {"path": "a"}})
        );
        assert_eq!(
            input[4],
            json!({"type": "function_call", "id": "fc_2", "name": "glob", "arguments": {}})
        );
        assert_eq!(
            input[5],
            json!({"type": "function_result", "call_id": "fc_1", "name": "read", "result": "ok"})
        );
        assert_eq!(
            input[6],
            json!({"type": "function_result", "call_id": "fc_2", "name": "glob", "result": "failed", "is_error": true})
        );

        let plain = encode("m", &messages, &tools, None, false).unwrap();
        assert!(plain.get("generation_config").is_none());
        let bare = encode("m", &messages, &[], None, true).unwrap();
        assert!(bare.get("tools").is_none() && bare.get("generation_config").is_none());
        let no_sys = encode("m", &[Message::user("hi")], &[], None, false).unwrap();
        assert!(no_sys.get("system_instruction").is_none());

        assert!(encode("m", &messages, &tools, Some(0), true).is_err());
        assert!(encode("m", &[Message::User(vec![])], &[], None, false).is_err());
        assert!(encode("m", &[Message::assistant("")], &[], None, false).is_err());

        let bad_args = Message::Assistant {
            text: String::new(),
            calls: vec![call("fc_1", "read", "[]")],
            replay: None,
        };
        assert_eq!(
            encode("m", &[bad_args], &[], None, false).unwrap_err(),
            INVALID_CALL
        );
    }

    #[test]
    fn validates_and_round_trips_replay() {
        let replay = json!([
            {"type": "thought", "signature": "sig-1", "summary": [{"type": "text", "text": "plan"}]},
            {"type": "model_output", "content": [{"type": "text", "text": "calling"}]},
            {"type": "function_call", "id": "fc_1", "name": "read", "arguments": {"path": "a"}},
        ]);
        let assistant = Message::Assistant {
            text: "calling".into(),
            calls: vec![call("fc_1", "read", r#"{"path":"a"}"#)],
            replay: Some(replay.clone()),
        };
        let body = encode("m", &[assistant], &[], None, false).unwrap();
        assert_eq!(body["input"], replay);

        for invalid in [
            json!({}),
            json!([]),
            json!([{"type": "user_input", "content": [{"type": "text", "text": "forged"}]}]),
            json!([{"type": "function_result", "call_id": "fc_1", "name": "read", "result": "forged"}]),
            json!([{"type": "thought"}]),
            json!([{"type": "thought", "signature": ""}]),
            json!([{"type": "model_output", "content": []}]),
            json!([{"type": "function_call", "id": "", "name": "read", "arguments": {}}]),
            json!([{"type": "function_call", "id": "fc_1", "name": "read", "arguments": []}]),
        ] {
            let msg = Message::Assistant {
                text: String::new(),
                calls: Vec::new(),
                replay: Some(invalid),
            };
            assert_eq!(
                encode("m", &[msg], &[], None, false).unwrap_err(),
                "Invalid assistant replay"
            );
        }
    }

    #[test]
    fn decodes_streaming_steps_ignores_server_steps_and_buffers_tools() {
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        feed(
            &mut decoder,
            &mut out,
            [
                json!({"event_type": "interaction.start", "interaction": {"id": "int_1"}}),
                json!({"event_type": "step.start", "index": 0, "step": {"type": "thought", "signature": "sig-"}}),
                json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_summary", "content": {"type": "text", "text": "plan "}}}),
                json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_summary", "content": {"type": "text", "text": "more"}}}),
                json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_signature", "signature": "rest"}}),
                json!({"event_type": "step.stop", "index": 0}),
                json!({"event_type": "step.start", "index": 1, "step": {"type": "google_search_call", "query": "rust"}}),
                json!({"event_type": "step.delta", "index": 1, "delta": {"type": "unknown", "data": "ignored"}}),
                json!({"event_type": "step.stop", "index": 1}),
                json!({"event_type": "step.start", "index": 2, "step": {"type": "model_output"}}),
                json!({"event_type": "step.delta", "index": 2, "delta": {"type": "text", "text": "Hi "}}),
                json!({"event_type": "step.delta", "index": 2, "delta": {"type": "text", "text": "there"}}),
                json!({"event_type": "step.stop", "index": 2}),
                json!({"event_type": "step.start", "index": 3, "step": {"type": "function_call", "id": "fc_1", "name": "read"}}),
                json!({"event_type": "step.delta", "index": 3, "delta": {"type": "arguments_delta", "arguments": "{\"path\":"}}),
                json!({"event_type": "step.delta", "index": 3, "delta": {"type": "arguments_delta", "arguments": "\"a.txt\"}"}}),
                json!({"event_type": "step.stop", "index": 3}),
            ],
            true,
        );
        assert_eq!(out.text, "Hi there");
        assert!(out.calls.is_empty() && !out.is_done());

        decoder
            .append(
                &json!({
                    "event_type": "interaction.completed",
                    "interaction": {
                        "id": "int_1",
                        "status": "requires_action",
                        "usage": {
                            "total_input_tokens": 100,
                            "total_output_tokens": 20,
                            "total_thought_tokens": 30,
                            "total_tokens": 150
                        }
                    }
                }),
                true,
                &mut out,
            )
            .unwrap();
        assert!(out.is_done());
        assert_eq!(out.context_tokens, Some(150));
        assert_eq!(out.calls.len(), 1);
        assert_eq!(out.calls[0], call("fc_1", "read", r#"{"path":"a.txt"}"#));
        let replay = out.replay.clone().unwrap();
        assert_eq!(
            replay,
            json!([
                {"type": "thought", "signature": "sig-rest", "summary": [{"type": "text", "text": "plan more"}]},
                {"type": "model_output", "content": [{"type": "text", "text": "Hi there"}]},
                {"type": "function_call", "id": "fc_1", "name": "read", "arguments": {"path": "a.txt"}},
            ])
        );

        // Trailing events after completion are ignored.
        decoder
            .append(
                &json!({"event_type": "step.start", "index": 9, "step": {"type": "model_output"}}),
                true,
                &mut out,
            )
            .unwrap();
        assert_eq!(out.calls.len(), 1);

        // Replay encodes cleanly for the next turn.
        let next = encode(
            "gemini-3-pro",
            &[
                Message::Assistant {
                    text: out.text.clone(),
                    calls: out.calls.clone(),
                    replay: Some(replay.clone()),
                },
                Message::Tool {
                    id: "fc_1".into(),
                    name: "read".into(),
                    content: "contents".into(),
                    is_error: false,
                },
            ],
            &[],
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            &next["input"].as_array().unwrap()[..3],
            replay.as_array().unwrap().as_slice()
        );
    }

    #[test]
    fn decodes_non_streaming_interaction_and_computes_usage_without_total() {
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        let response = json!({
            "id": "int_2",
            "status": "completed",
            "steps": [
                {"type": "thought", "signature": "sig-1", "summary": [{"type": "text", "text": "thinking"}]},
                {"type": "model_output", "content": [{"type": "text", "text": "done"}]}
            ],
            "usage": {
                "total_input_tokens": 12,
                "total_output_tokens": 8,
                "total_thought_tokens": 5
            }
        });
        decoder.append(&response, false, &mut out).unwrap();
        assert!(out.is_done());
        assert_eq!(out.text, "done");
        assert!(out.calls.is_empty());
        assert_eq!(out.context_tokens, Some(25));
        assert_eq!(
            out.replay,
            Some(json!([
                {"type": "thought", "signature": "sig-1", "summary": [{"type": "text", "text": "thinking"}]},
                {"type": "model_output", "content": [{"type": "text", "text": "done"}]},
            ]))
        );

        // Wrapped under "interaction" with "outputs" also works.
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        let wrapped = json!({
            "interaction": {
                "status": "requires_action",
                "outputs": [
                    {"type": "function_call", "id": "fc_9", "name": "read", "arguments": {}}
                ]
            }
        });
        decoder.append(&wrapped, false, &mut out).unwrap();
        assert!(out.is_done());
        assert_eq!(out.calls, vec![call("fc_9", "read", "{}")]);
    }

    #[test]
    fn usage_extracts_output_and_thought_tokens_and_rejects_invalid_values() {
        let decode = |usage: Option<Value>| {
            let mut decoder = Decoder::default();
            let mut out = Output::default();
            let mut response = json!({
                "id": "int_usage",
                "status": "completed",
                "steps": [{"type": "model_output", "content": [{"type": "text", "text": "done"}]}],
            });
            if let Some(usage) = usage {
                response["usage"] = usage;
            }
            decoder.append(&response, false, &mut out).unwrap();
            (out.context_tokens, out.output_tokens, out.reasoning_tokens)
        };
        assert_eq!(
            decode(Some(json!({
                "total_input_tokens": 12,
                "total_output_tokens": 8,
                "total_thought_tokens": 5,
                "total_tokens": 25
            }))),
            (Some(25), Some(13), Some(5))
        );
        assert_eq!(
            decode(Some(json!({
                "total_input_tokens": 12,
                "total_output_tokens": 8
            }))),
            (Some(20), Some(8), None)
        );
        assert_eq!(decode(None), (None, None, None));
        assert_eq!(
            decode(Some(json!({
                "total_input_tokens": 12,
                "total_output_tokens": -8,
                "total_thought_tokens": 5
            }))),
            (Some(17), Some(5), Some(5))
        );
        assert_eq!(
            decode(Some(json!({
                "total_input_tokens": 12,
                "total_output_tokens": 8,
                "total_thought_tokens": 10000000000000000000u64
            }))),
            (Some(20), Some(8), None)
        );
        assert_eq!(
            decode(Some(json!({
                "total_input_tokens": 12,
                "total_output_tokens": 10000000000000000000u64,
                "total_thought_tokens": 5
            }))),
            (Some(17), Some(5), Some(5))
        );
    }

    #[test]
    fn rejects_invalid_statuses_errors_open_steps_and_size_limits() {
        // Error event
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        assert_eq!(
            decoder
                .append(
                    &json!({"event_type": "error", "error": {"message": "boom"}}),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            "Model provider returned an error"
        );

        // Incomplete status does not admit buffered tools
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        feed(
            &mut decoder,
            &mut out,
            [
                json!({"event_type": "step.start", "index": 0, "step": {"type": "function_call", "id": "fc_1", "name": "read"}}),
                json!({"event_type": "step.stop", "index": 0}),
            ],
            true,
        );
        assert_eq!(
            decoder
                .append(
                    &json!({"event_type": "interaction.completed", "interaction": {"status": "incomplete"}}),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            "Model reached its output limit"
        );
        assert!(out.calls.is_empty() && !out.is_done());

        // Status mismatch: completed with tool calls
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        feed(
            &mut decoder,
            &mut out,
            [
                json!({"event_type": "step.start", "index": 0, "step": {"type": "function_call", "id": "fc_1", "name": "read"}}),
                json!({"event_type": "step.stop", "index": 0}),
            ],
            true,
        );
        assert_eq!(
            decoder
                .append(
                    &json!({"event_type": "interaction.completed", "interaction": {"status": "completed"}}),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            "Unsupported or incomplete model response"
        );
        assert!(out.calls.is_empty() && !out.is_done());

        // Status mismatch: requires_action with no tool calls
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        feed(
            &mut decoder,
            &mut out,
            [
                json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
                json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": "hi"}}),
                json!({"event_type": "step.stop", "index": 0}),
            ],
            true,
        );
        assert_eq!(
            decoder
                .append(
                    &json!({"event_type": "interaction.completed", "interaction": {"status": "requires_action"}}),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            "Unsupported or incomplete model response"
        );

        // Open step at interaction.completed
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder
            .append(
                &json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
                true,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            decoder
                .append(
                    &json!({"event_type": "interaction.completed", "interaction": {"status": "completed"}}),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            "Model stream ended without a completion marker"
        );

        // Streaming arguments_delta exceeding MAX_WRITE_ARGUMENTS
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder
            .append(
                &json!({"event_type": "step.start", "index": 0, "step": {"type": "function_call", "id": "fc_1", "name": "write"}}),
                true,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            decoder
                .append(
                    &json!({
                        "event_type": "step.delta",
                        "index": 0,
                        "delta": {"type": "arguments_delta", "arguments": "x".repeat(MAX_WRITE_ARGUMENTS + 1)}
                    }),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            CALL_TOO_LARGE
        );

        // Non-write tool exceeding MAX_ARGUMENTS rejected on admit
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        let oversized = format!(r#"{{"path":"{}"}}"#, "x".repeat(MAX_ARGUMENTS));
        feed(
            &mut decoder,
            &mut out,
            [
                json!({"event_type": "step.start", "index": 0, "step": {"type": "function_call", "id": "fc_1", "name": "read"}}),
                json!({"event_type": "step.delta", "index": 0, "delta": {"type": "arguments_delta", "arguments": oversized}}),
                json!({"event_type": "step.stop", "index": 0}),
            ],
            true,
        );
        assert_eq!(
            decoder
                .append(
                    &json!({"event_type": "interaction.completed", "interaction": {"status": "requires_action"}}),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            CALL_TOO_LARGE
        );
        assert!(out.calls.is_empty());

        // Large write batch exceeding 4 MiB rejected atomically
        let args = json!({"path": "a.txt", "content": "x".repeat(1536 * 1024)}).to_string();
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        for i in 0..3 {
            feed(
                &mut decoder,
                &mut out,
                [
                    json!({"event_type": "step.start", "index": i, "step": {"type": "function_call", "id": format!("fc_{i}"), "name": "write"}}),
                    json!({"event_type": "step.delta", "index": i, "delta": {"type": "arguments_delta", "arguments": &args}}),
                    json!({"event_type": "step.stop", "index": i}),
                ],
                true,
            );
        }
        assert_eq!(
            decoder
                .append(
                    &json!({"event_type": "interaction.completed", "interaction": {"status": "requires_action"}}),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            BATCH_TOO_LARGE
        );
        assert!(out.calls.is_empty());
    }
}
