//! OpenAI Responses (/responses) encoding and decoding. Tools are admitted only
//! from a completed response, and replay keeps only normalized model output.
use super::{
    message::{Call, Message, Part, Tool},
    stream::{CALL_TOO_LARGE, MAX_WRITE_ARGUMENTS, Output},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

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
    codex_mode: bool,
) -> Result<Value, &'static str> {
    let mut input = Vec::new();
    let system_role = if codex_mode { "developer" } else { "system" };
    for message in messages {
        match message {
            Message::System(text) => input.push(json!({"role": system_role, "content": text})),
            Message::User(parts) => {
                let content: Vec<Value> = parts
                    .iter()
                    .map(|part| match part {
                        Part::Text(text) => json!({"type": "input_text", "text": text}),
                        Part::Image { mime, data } => {
                            let mut image = json!({"type": "input_image"});
                            image["image_url"] =
                                Value::String(format!("data:{mime};base64,{data}"));
                            image
                        }
                    })
                    .collect();
                let mut item = json!({"role": "user"});
                item["content"] = Value::Array(content);
                input.push(item);
            }
            Message::Assistant {
                text,
                calls,
                replay,
            } => {
                if let Some(replay) = replay {
                    let Value::Array(items) = replay else {
                        return Err("Invalid model replay");
                    };
                    if items.is_empty() || !items.iter().all(valid_replay_item) {
                        return Err("Invalid model replay");
                    }
                    input.extend(items.iter().cloned());
                } else {
                    if !text.is_empty() {
                        input.push(json!({"role": "assistant", "content": text}));
                    }
                    input.extend(calls.iter().map(|call| {
                        json!({"type": "function_call", "call_id": call.id, "name": call.name, "arguments": call.arguments})
                    }));
                }
            }
            Message::Tool { id, content, .. } => input.push(json!({
                "type": "function_call_output",
                "call_id": id,
                "output": content,
            })),
        }
    }
    let mut body = json!({"model": model, "input": null, "stream": true, "store": false, "include": ["reasoning.encrypted_content"]});
    body["input"] = Value::Array(input);
    if !codex_mode && let Some(max) = max {
        body["max_output_tokens"] = json!(max);
    }
    if !tools.is_empty() {
        let encoded: Vec<Value> = tools
            .iter()
            .map(|tool| {
                // Keep optional tool arguments optional when the API normalizes schemas.
                let mut item = json!({
                    "type": "function", "name": tool.name,
                    "parameters": tool.parameters, "strict": false
                });
                if !tool.description.is_empty() {
                    item["description"] = json!(tool.description);
                }
                item
            })
            .collect();
        body["tools"] = Value::Array(encoded);
        if send_choice {
            body["tool_choice"] = json!("auto");
        }
        if codex_mode {
            body["parallel_tool_calls"] = json!(true);
        }
    }
    Ok(body)
}

fn index(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn valid_replay_item(item: &Value) -> bool {
    let Some(object) = item.as_object() else {
        return false;
    };
    if object
        .get("role")
        .is_some_and(|role| role.as_str() != Some("assistant"))
    {
        return false;
    }
    match object.get("type").and_then(Value::as_str) {
        Some("reasoning") => object
            .get("encrypted_content")
            .is_none_or(|value| value.is_null() || value.is_string()),
        Some("message") => object.get("role").and_then(Value::as_str) == Some("assistant"),
        Some("function_call") => {
            object.get("call_id").is_some_and(Value::is_string)
                && object.get("name").is_some_and(Value::is_string)
                && object.get("arguments").is_some_and(Value::is_string)
        }
        _ => false,
    }
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn key(event: &Value, part: &str, kind: u8) -> (u64, u64, u8) {
    (index(event, "output_index"), index(event, part), kind)
}

fn incomplete_error(response: &Value) -> &'static str {
    match response
        .get("incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
    {
        Some("max_output_tokens") => "Model reached its output limit",
        Some("content_filter") => "Model response was filtered",
        _ => "Unsupported or incomplete model response",
    }
}

#[derive(Default)]
pub(super) struct Decoder {
    streamed: HashMap<(u64, u64, u8), String>,
    args: BTreeMap<u64, String>,
    done_items: BTreeMap<u64, Value>,
    refused: bool,
}

impl Decoder {
    pub(super) fn append(
        &mut self,
        event: &Value,
        stream: bool,
        out: &mut Output,
    ) -> Result<(), &'static str> {
        let obj = event.as_object().ok_or("Invalid model response")?;
        if !stream {
            return self.finish_response(event, false, out);
        }
        match obj.get("type").and_then(Value::as_str) {
            Some("response.output_text.delta") => {
                let k = key(event, "content_index", 0);
                self.emit(k, field(event, "delta"), false, true, out)
            }
            Some("response.reasoning_summary_text.delta") => {
                let k = key(event, "summary_index", 1);
                self.emit(k, field(event, "delta"), true, true, out)
            }
            Some("response.refusal.delta") => {
                let text = field(event, "delta");
                self.refused |= !text.is_empty();
                self.emit(key(event, "content_index", 2), text, false, true, out)
            }
            Some("response.function_call_arguments.delta") => {
                let delta = field(event, "delta");
                let args = self.args.entry(index(event, "output_index")).or_default();
                if args.len().saturating_add(delta.len()) > MAX_WRITE_ARGUMENTS {
                    return Err(CALL_TOO_LARGE);
                }
                args.push_str(delta);
                Ok(())
            }
            Some("response.function_call_arguments.done") => {
                let full = field(event, "arguments");
                if full.len() > MAX_WRITE_ARGUMENTS {
                    return Err(CALL_TOO_LARGE);
                }
                let args = self.args.entry(index(event, "output_index")).or_default();
                if !args.is_empty() && args != full {
                    return Err("Invalid model tool call");
                }
                args.clear();
                args.push_str(full);
                Ok(())
            }
            Some("response.output_item.done") => {
                let item = obj.get("item").ok_or("Invalid model response")?;
                self.done_items
                    .insert(index(event, "output_index"), item.clone());
                Ok(())
            }
            Some("response.completed" | "response.done") => {
                let response = obj.get("response").ok_or("Invalid model response")?;
                self.finish_response(response, true, out)
            }
            Some("response.incomplete") => {
                let response = obj.get("response").ok_or("Invalid model response")?;
                Err(incomplete_error(response))
            }
            Some("response.failed") | Some("error") => Err("Model provider returned an error"),
            _ => Ok(()),
        }
    }

    fn finish_response(
        &mut self,
        response: &Value,
        stream: bool,
        out: &mut Output,
    ) -> Result<(), &'static str> {
        let obj = response.as_object().ok_or("Invalid model response")?;
        if obj.get("error").is_some_and(|error| !error.is_null()) {
            return Err("Model provider returned an error");
        }
        let status = obj.get("status").and_then(Value::as_str);
        if !stream && status.is_none() {
            return Err("Missing model status");
        }
        match status.unwrap_or("completed") {
            "completed" => {}
            "incomplete" => return Err(incomplete_error(response)),
            "failed" => return Err("Model provider returned an error"),
            _ => return Err("Unsupported or incomplete model response"),
        }
        let output = obj.get("output").and_then(Value::as_array);
        let (calls, replay) = match output {
            Some(items) if !items.is_empty() => self.apply(
                items.iter().enumerate().map(|(i, item)| (i as u64, item)),
                out,
            )?,
            _ if stream => {
                let done = std::mem::take(&mut self.done_items);
                self.apply(done.iter().map(|(i, item)| (*i, item)), out)?
            }
            Some(_) => (Vec::new(), Vec::new()),
            None => return Err("Missing model output"),
        };
        if !self.args.is_empty() || (self.refused && !calls.is_empty()) {
            return Err("Invalid model tool call");
        }
        if !self.streamed.is_empty() {
            return Err("Invalid model text");
        }
        if !replay.is_empty() {
            out.replay(Value::Array(replay))?;
        }
        out.admit(calls)?;
        if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
            let get = |key: &str| {
                usage
                    .get(key)
                    .and_then(Value::as_u64)
                    .filter(|&n| n <= i64::MAX as u64)
            };
            let (i, o) = (get("input_tokens"), get("output_tokens"));
            out.usage(i, o, get("total_tokens"));
            let cached = usage
                .get("input_tokens_details")
                .and_then(Value::as_object)
                .and_then(|details| details.get("cached_tokens"))
                .and_then(Value::as_u64);
            out.cache_usage(i, cached);
            let reasoning = usage
                .get("output_tokens_details")
                .and_then(Value::as_object)
                .and_then(|details| details.get("reasoning_tokens"))
                .and_then(Value::as_u64);
            // Responses reports the full usage snapshot in the terminal event.
            out.reasoning_usage(reasoning.filter(|n| o.is_some_and(|total| *n <= total)));
        }
        out.done();
        Ok(())
    }

    fn apply<'a>(
        &mut self,
        items: impl Iterator<Item = (u64, &'a Value)>,
        out: &mut Output,
    ) -> Result<(Vec<Call>, Vec<Value>), &'static str> {
        let mut calls = Vec::new();
        let mut replay = Vec::new();
        for (index, item) in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if item
                .get("role")
                .is_some_and(|role| role.as_str() != Some("assistant"))
            {
                continue;
            }
            match field(item, "type") {
                "reasoning" => {
                    if obj
                        .get("encrypted_content")
                        .is_some_and(|value| !value.is_null() && !value.is_string())
                    {
                        return Err("Invalid model reasoning signature");
                    }
                    if let Some(parts) = obj.get("summary").and_then(Value::as_array) {
                        for (i, part) in parts.iter().enumerate() {
                            let k = (index, i as u64, 1);
                            self.emit(k, field(part, "text"), true, false, out)?;
                        }
                    }
                    replay.push(item.clone());
                }
                "message" if field(item, "role") == "assistant" => {
                    let mut content = Vec::new();
                    if let Some(parts) = obj.get("content").and_then(Value::as_array) {
                        for (i, part) in parts.iter().enumerate() {
                            let kind = match field(part, "type") {
                                "output_text" => 0,
                                "refusal" => 2,
                                _ => continue,
                            };
                            let text = if kind == 2 {
                                field(part, "refusal")
                            } else {
                                field(part, "text")
                            };
                            self.refused |= kind == 2 && !text.is_empty();
                            self.emit((index, i as u64, kind), text, false, false, out)?;
                            content.push(part.clone());
                        }
                    }
                    if !content.is_empty() {
                        let mut normalized = obj.clone();
                        normalized.insert("content".into(), Value::Array(content));
                        replay.push(Value::Object(normalized));
                    }
                }
                "function_call" => {
                    let arguments = field(item, "arguments");
                    if !matches!(field(item, "status"), "" | "completed")
                        || self
                            .args
                            .remove(&index)
                            .is_some_and(|expected| expected != arguments)
                    {
                        return Err("Invalid model tool call");
                    }
                    if arguments.len() > MAX_WRITE_ARGUMENTS {
                        return Err(CALL_TOO_LARGE);
                    }
                    calls.push(Call {
                        id: field(item, "call_id").into(),
                        name: field(item, "name").into(),
                        arguments: arguments.into(),
                    });
                    replay.push(item.clone());
                }
                _ => {}
            }
        }
        Ok((calls, replay))
    }

    fn emit(
        &mut self,
        key: (u64, u64, u8),
        text: &str,
        thinking: bool,
        delta: bool,
        out: &mut Output,
    ) -> Result<(), &'static str> {
        if text.is_empty() {
            return Ok(());
        }
        if delta {
            send(out, text, thinking)?;
            self.streamed.entry(key).or_default().push_str(text);
            return Ok(());
        }
        if let Some(prefix) = self.streamed.remove(&key) {
            if !text.starts_with(&prefix) {
                return Err("Invalid model text");
            }
            send(out, &text[prefix.len()..], thinking)?;
        } else {
            send(out, text, thinking)?;
        }
        Ok(())
    }
}

fn send(out: &mut Output, text: &str, thinking: bool) -> Result<(), &'static str> {
    if thinking {
        out.thinking(text)
    } else {
        out.text(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::stream::BATCH_TOO_LARGE;
    use serde_json::json;

    macro_rules! app {
        ($d:expr, $e:expr, $s:expr, $o:expr) => {
            $d.append(&$e, $s, &mut $o).unwrap()
        };
    }

    macro_rules! reject {
        ($d:expr, $e:expr, $s:expr, $o:expr, $m:expr) => {
            assert_eq!(err(&mut $d, &$e, $s, &mut $o), $m)
        };
    }

    fn err(decoder: &mut Decoder, event: &Value, stream: bool, out: &mut Output) -> &'static str {
        decoder.append(event, stream, out).unwrap_err()
    }

    fn call(id: &str) -> Call {
        Call {
            id: id.into(),
            name: "read".into(),
            arguments: r#"{"path":"a"}"#.into(),
        }
    }

    #[test]
    fn encodes_replay_and_rebuilds_without_it() {
        let replay = json!([{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"think"}],"encrypted_content":"sig"},{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]},{"id":"fc_1","type":"function_call","call_id":"call-1","name":"read","arguments":"{\"path\":\"a\"}"}]);
        let messages = [
            Message::System("sys".into()),
            Message::User(vec![
                Part::Text("look".into()),
                Part::Image {
                    mime: "image/png".into(),
                    data: "aGVsbG8=".into(),
                },
            ]),
            Message::Assistant {
                text: "answer".into(),
                calls: vec![call("call-1")],
                replay: Some(replay.clone()),
            },
            Message::Tool {
                id: "call-1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
            },
        ];
        let tools = [Tool {
            name: "read".into(),
            description: "Read".into(),
            parameters: json!({"type": "object"}),
        }];
        let body = encode("demo", &messages, &tools, Some(4096), true).unwrap();
        assert_eq!(body["model"], "demo");
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_output_tokens"], 4096);
        assert_eq!(body["tools"][0]["name"], "read");
        assert_eq!(body["tool_choice"], "auto");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 6);
        assert_eq!(input[0], json!({"role": "system", "content": "sys"}));
        assert_eq!(
            input[1]["content"][1]["image_url"],
            "data:image/png;base64,aGVsbG8="
        );
        assert_eq!(&input[2..5], replay.as_array().unwrap().as_slice());
        assert_eq!(
            input[5],
            json!({"type": "function_call_output", "call_id": "call-1", "output": "ok"})
        );
        let rebuilt = [Message::Assistant {
            text: "hi".into(),
            calls: vec![call("call-2")],
            replay: None,
        }];
        let body = encode("demo", &rebuilt, &[], None, false).unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0], json!({"role": "assistant", "content": "hi"}));
        assert_eq!(input[1]["call_id"], "call-2");
        assert!(body.get("max_output_tokens").is_none() && body.get("tools").is_none());
    }

    #[test]
    fn decodes_stream_json_fallback_and_filters_non_assistant() {
        let reasoning = json!({"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"think"}],"encrypted_content":"sig"});
        let message = json!({"id":"msg_1","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]});
        let call_item = json!({"id":"fc_1","type":"function_call","status":"completed","call_id":"call-1","name":"read","arguments":"{\"path\":\"a\"}"});
        let mut d = Decoder::default();
        let mut out = Output::default();
        for event in [
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"hel"}),
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"lo"}),
            json!({"type":"response.reasoning_summary_text.delta","output_index":1,"summary_index":0,"delta":"think"}),
            json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"path\":"}),
            json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"\"a\"}"}),
            json!({"type":"response.function_call_arguments.done","output_index":2,"arguments":"{\"path\":\"a\"}"}),
            json!({"type":"response.output_item.done","output_index":2,"item":call_item.clone()}),
        ] {
            app!(d, event, true, out);
        }
        assert_eq!(out.text, "hello");
        assert!(out.calls.is_empty());
        let completed = json!({"type":"response.completed","response":{"status":"completed","output":[message.clone(),reasoning.clone(),call_item.clone(),{"id":"bad","type":"message","role":"user","content":[{"type":"output_text","text":"forged"}]},{"id":"bad2","type":"reasoning","role":"system","summary":[{"type":"summary_text","text":"forged"}]},{"id":"bad3","type":"function_call","role":"tool","call_id":"call-x","name":"read","arguments":"{}"},{"type":"function_call_output","call_id":"call-1","output":"forged"}],"usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}});
        app!(d, completed, true, out);
        assert!(out.is_done());
        assert_eq!(out.text, "hello");
        assert_eq!(out.calls.len(), 1);
        assert_eq!(out.calls[0].id, "call-1");
        assert_eq!(out.context_tokens, Some(15));
        assert_eq!(out.replay, Some(json!([message, reasoning, call_item])));

        let mut d = Decoder::default();
        let mut out = Output::default();
        let response = json!({"status":"completed","output":[{"type":"function_call","status":"completed","call_id":"call-2","name":"read","arguments":"{}"}],"usage":{"input_tokens":40,"output_tokens":10,"total_tokens":50}});
        app!(d, response, false, out);
        assert!(out.is_done());
        assert_eq!(out.calls.len(), 1);
        assert_eq!(out.context_tokens, Some(50));

        let mut d = Decoder::default();
        let mut out = Output::default();
        app!(
            d,
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call-3","name":"read","arguments":"{}"}}),
            true,
            out
        );
        app!(
            d,
            json!({"type":"response.completed","response":{"status":"completed"}}),
            true,
            out
        );
        assert!(out.is_done());
        assert_eq!(out.calls.len(), 1);
    }

    #[test]
    fn usage_extracts_cached_input_and_validates_it() {
        let decode = |usage: Option<Value>| {
            let mut d = Decoder::default();
            let mut out = Output::default();
            let mut response = json!({
                "status": "completed",
                "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}],
            });
            if let Some(usage) = usage {
                response["usage"] = usage;
            }
            app!(d, response, false, out);
            (out.context_tokens, out.input_tokens, out.cached_tokens)
        };
        assert_eq!(
            decode(Some(json!({
                "input_tokens": 100,
                "output_tokens": 20,
                "total_tokens": 120,
                "input_tokens_details": {"cached_tokens": 40}
            }))),
            (Some(120), Some(100), Some(40))
        );
        assert_eq!(
            decode(Some(json!({"input_tokens": 100, "output_tokens": 20}))),
            (Some(120), Some(100), None)
        );
        assert_eq!(
            decode(Some(json!({
                "input_tokens": 100,
                "output_tokens": 20,
                "input_tokens_details": {"cached_tokens": 101}
            }))),
            (Some(120), Some(100), None)
        );
        assert_eq!(
            decode(Some(json!({
                "input_tokens": 100,
                "output_tokens": 20,
                "input_tokens_details": {"cached_tokens": 10000000000000000000u64}
            }))),
            (Some(120), Some(100), None)
        );
        assert_eq!(
            decode(Some(json!({
                "output_tokens": 20,
                "input_tokens_details": {"cached_tokens": 10}
            }))),
            (None, None, None)
        );
        assert_eq!(decode(None), (None, None, None));

        let mut d = Decoder::default();
        let mut out = Output::default();
        app!(
            d,
            json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "hi"}),
            true,
            out
        );
        app!(
            d,
            json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}],
                    "usage": {
                        "input_tokens": 80,
                        "output_tokens": 5,
                        "total_tokens": 85,
                        "input_tokens_details": {"cached_tokens": 32}
                    }
                }
            }),
            true,
            out
        );
        assert_eq!(
            (out.context_tokens, out.input_tokens, out.cached_tokens),
            (Some(85), Some(80), Some(32))
        );
    }

    #[test]
    fn usage_extracts_output_and_reasoning_tokens() {
        let decode = |usage: Option<Value>| {
            let mut d = Decoder::default();
            let mut out = Output::default();
            let mut response = json!({
                "status": "completed",
                "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}],
            });
            if let Some(usage) = usage {
                response["usage"] = usage;
            }
            app!(d, response, false, out);
            (out.context_tokens, out.output_tokens, out.reasoning_tokens)
        };
        assert_eq!(
            decode(Some(json!({
                "input_tokens": 100,
                "output_tokens": 20,
                "total_tokens": 120,
                "output_tokens_details": {"reasoning_tokens": 7}
            }))),
            (Some(120), Some(20), Some(7))
        );
        assert_eq!(
            decode(Some(json!({"input_tokens": 100, "output_tokens": 20}))),
            (Some(120), Some(20), None)
        );
        assert_eq!(decode(None), (None, None, None));
        assert_eq!(
            decode(Some(json!({
                "input_tokens": 100,
                "output_tokens": -20,
                "output_tokens_details": {"reasoning_tokens": 7}
            }))),
            (None, None, None)
        );
        assert_eq!(
            decode(Some(json!({
                "input_tokens": 100,
                "output_tokens": 20,
                "output_tokens_details": {"reasoning_tokens": 21}
            }))),
            (Some(120), Some(20), None)
        );
        assert_eq!(
            decode(Some(json!({
                "input_tokens": 100,
                "output_tokens": 20,
                "output_tokens_details": {"reasoning_tokens": 10000000000000000000u64}
            }))),
            (Some(120), Some(20), None)
        );
        assert_eq!(
            decode(Some(json!({
                "input_tokens": 100,
                "output_tokens": 10000000000000000000u64,
                "output_tokens_details": {"reasoning_tokens": 7}
            }))),
            (None, None, None)
        );
    }

    #[test]
    fn rejects_unsafe_terminal_states() {
        let mut d = Decoder::default();
        let mut out = Output::default();
        let no_status = json!({"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}]});
        reject!(d, no_status, false, out, "Missing model status");
        assert!(!out.is_done());

        for status in ["incomplete", "in_progress"] {
            let mut d = Decoder::default();
            let mut out = Output::default();
            let event = json!({"status":"completed","output":[{"type":"function_call","status":status,"call_id":"call-1","name":"read","arguments":"{}"}]});
            reject!(d, event, false, out, "Invalid model tool call");
            assert!(out.calls.is_empty());
        }

        let mut d = Decoder::default();
        let mut out = Output::default();
        app!(
            d,
            json!({"type":"response.refusal.delta","output_index":0,"content_index":0,"delta":"no"}),
            true,
            out
        );
        let completed = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","status":"completed","call_id":"call-1","name":"read","arguments":"{}"}]}});
        reject!(d, completed, true, out, "Invalid model tool call");
        assert!(out.calls.is_empty());

        let mut d = Decoder::default();
        let mut out = Output::default();
        app!(
            d,
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\":\"a\"}"}),
            true,
            out
        );
        let completed = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","status":"completed","call_id":"call-1","name":"read","arguments":"{\"path\":\"b\"}"}]}});
        reject!(d, completed, true, out, "Invalid model tool call");
        assert!(out.calls.is_empty());

        let mut d = Decoder::default();
        let mut out = Output::default();
        app!(
            d,
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"hello"}),
            true,
            out
        );
        let completed = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"world"}]}]}});
        reject!(d, completed, true, out, "Invalid model text");

        let mut d = Decoder::default();
        let mut out = Output::default();
        app!(
            d,
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call-1","name":"read","arguments":"{}"}}),
            true,
            out
        );
        assert!(out.calls.is_empty() && !out.is_done());

        let mut d = Decoder::default();
        let mut out = Output::default();
        let refused = json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"no"}]},{"type":"function_call","call_id":"call-1","name":"read","arguments":"{}"}]});
        reject!(d, refused, false, out, "Invalid model tool call");
        assert!(out.calls.is_empty());
    }

    #[test]
    fn accepts_large_write_and_rejects_oversize_arguments_and_batches() {
        let args = json!({"path": "a.txt", "content": "x".repeat(100 * 1024)}).to_string();
        let reasoning = json!({"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"plan"}],"encrypted_content":"sig-write"});
        let call = json!({"type":"function_call","status":"completed","call_id":"call-1","name":"write","arguments":args});
        let response = json!({"status":"completed","output":[reasoning, call]});
        let mut d = Decoder::default();
        let mut out = Output::default();
        app!(d, response, false, out);
        assert_eq!(out.calls.len(), 1);
        assert_eq!(out.calls[0].name, "write");
        assert_eq!(
            out.replay.as_ref().unwrap()[0]["encrypted_content"],
            "sig-write"
        );

        let oversized = json!({"path": "a.txt", "content": "x".repeat(64 * 1024)}).to_string();
        let read = json!({"status":"completed","output":[{"type":"function_call","status":"completed","call_id":"call-1","name":"read","arguments":oversized}]});
        let mut d = Decoder::default();
        let mut out = Output::default();
        reject!(d, read, false, out, CALL_TOO_LARGE);
        assert!(out.calls.is_empty());

        let mut d = Decoder::default();
        let mut out = Output::default();
        assert_eq!(
            d.append(
                &json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"x".repeat(MAX_WRITE_ARGUMENTS + 1)}),
                true,
                &mut out,
            )
            .unwrap_err(),
            CALL_TOO_LARGE
        );
        let mut d = Decoder::default();
        let mut out = Output::default();
        assert_eq!(
            d.append(
                &json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":"x".repeat(MAX_WRITE_ARGUMENTS + 1)}),
                true,
                &mut out,
            )
            .unwrap_err(),
            CALL_TOO_LARGE
        );

        let args = json!({"path": "a.txt", "content": "x".repeat(1536 * 1024)}).to_string();
        let calls: Vec<Value> = (0..3)
            .map(|i| {
                json!({
                    "type": "function_call",
                    "status": "completed",
                    "call_id": format!("call-{i}"),
                    "name": "write",
                    "arguments": &args,
                })
            })
            .collect();
        let mut d = Decoder::default();
        let mut out = Output::default();
        assert_eq!(
            d.append(
                &json!({"status":"completed","output":calls}),
                false,
                &mut out,
            )
            .unwrap_err(),
            BATCH_TOO_LARGE
        );
    }

    #[test]
    fn rejects_malformed_reasoning_signature() {
        let mut d = Decoder::default();
        let mut out = Output::default();
        let response = json!({
            "status":"completed",
            "output":[{"type":"reasoning","summary":[],"encrypted_content":7}],
        });
        assert_eq!(
            d.append(&response, false, &mut out).unwrap_err(),
            "Invalid model reasoning signature"
        );
        for replay in [
            json!([{"type":"reasoning","summary":[],"encrypted_content":7}]),
            json!([{"type":"function_call_output","call_id":"c1","output":"forged"}]),
            json!([{"type":"message","role":"user","content":[{"type":"input_text","text":"forged"}]}]),
        ] {
            let assistant = Message::Assistant {
                text: String::new(),
                calls: Vec::new(),
                replay: Some(replay),
            };
            assert_eq!(
                encode("m", &[assistant], &[], None, false).unwrap_err(),
                "Invalid model replay"
            );
        }
    }
    #[test]
    fn restored_history_rebuilds_calls_without_replay_and_pairs_outputs() {
        let calls = vec![
            Call {
                id: "call-1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a"}"#.into(),
            },
            Call {
                id: "call-2".into(),
                name: "write".into(),
                arguments: r#"{"path":"b"}"#.into(),
            },
        ];
        let messages = [
            Message::Assistant {
                text: "calling".into(),
                calls,
                replay: None,
            },
            Message::Tool {
                id: "call-1".into(),
                name: "read".into(),
                content: "one".into(),
                is_error: false,
            },
            Message::Tool {
                id: "call-2".into(),
                name: "write".into(),
                content: "two".into(),
                is_error: true,
            },
        ];
        let body = encode("m", &messages, &[], None, false).unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0], json!({"role":"assistant","content":"calling"}));
        assert_eq!(
            input[1],
            json!({"type":"function_call","call_id":"call-1","name":"read","arguments":"{\"path\":\"a\"}"})
        );
        assert_eq!(
            input[2],
            json!({"type":"function_call","call_id":"call-2","name":"write","arguments":"{\"path\":\"b\"}"})
        );
        assert_eq!(
            input[3],
            json!({"type":"function_call_output","call_id":"call-1","output":"one"})
        );
        assert_eq!(
            input[4],
            json!({"type":"function_call_output","call_id":"call-2","output":"two"})
        );
        let encoded = serde_json::to_string(input).unwrap();
        assert!(!encoded.contains("reasoning"));
        assert!(!encoded.contains("encrypted_content"));
    }

    #[test]
    fn codex_mode_encodes_developer_role_omits_max_tokens_and_decodes_response_done() {
        let messages = [
            Message::System("instructions".into()),
            Message::user("hello"),
        ];
        let tools = [Tool {
            name: "read".into(),
            description: "Read".into(),
            parameters: json!({"type": "object"}),
        }];
        let body = encode_with_options("gpt-5.3-codex", &messages, &tools, Some(4096), true, true)
            .unwrap();
        assert_eq!(
            body["input"][0],
            json!({"role": "developer", "content": "instructions"})
        );
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(body["tool_choice"], "auto");

        // Without tools, parallel_tool_calls is omitted.
        let bare =
            encode_with_options("gpt-5.3-codex", &messages, &[], Some(4096), true, true).unwrap();
        assert!(bare.get("max_output_tokens").is_none());
        assert!(bare.get("parallel_tool_calls").is_none());
        assert!(bare.get("tools").is_none());

        // Non-codex mode keeps system role and max_output_tokens.
        let standard =
            encode_with_options("gpt-5.3", &messages, &tools, Some(4096), true, false).unwrap();
        assert_eq!(
            standard["input"][0],
            json!({"role": "system", "content": "instructions"})
        );
        assert_eq!(standard["max_output_tokens"], 4096);
        assert!(standard.get("parallel_tool_calls").is_none());

        // response.done terminates streams identically to response.completed.
        let call_item = json!({
            "id": "fc_1",
            "type": "function_call",
            "status": "completed",
            "call_id": "call-codex",
            "name": "read",
            "arguments": r#"{"path":"a"}"#,
        });
        let mut d = Decoder::default();
        let mut out = Output::default();
        app!(
            d,
            json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "hi"}),
            true,
            out
        );
        app!(
            d,
            json!({"type": "response.output_item.done", "output_index": 1, "item": call_item.clone()}),
            true,
            out
        );
        assert!(out.calls.is_empty() && !out.is_done());
        app!(
            d,
            json!({
                "type": "response.done",
                "response": {
                    "status": "completed",
                    "output": [
                        {"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]},
                        call_item,
                    ],
                    "usage": {"input_tokens": 20, "output_tokens": 10, "total_tokens": 30},
                }
            }),
            true,
            out
        );
        assert!(out.is_done());
        assert_eq!(out.text, "hi");
        assert_eq!(out.calls.len(), 1);
        assert_eq!(out.calls[0].id, "call-codex");
        assert_eq!(out.context_tokens, Some(30));

        // response.done with incomplete status still rejects without admitting calls.
        let mut d = Decoder::default();
        let mut out = Output::default();
        reject!(
            d,
            json!({
                "type": "response.done",
                "response": {
                    "status": "incomplete",
                    "incomplete_details": {"reason": "max_output_tokens"},
                }
            }),
            true,
            out,
            "Model reached its output limit"
        );
        assert!(!out.is_done());
    }
}
