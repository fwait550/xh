//! openai-completion request encoding, fragmented calls and usage trailers.
use super::{
    message::{Call, Message, Part, Tool},
    stream::{CALL_TOO_LARGE, MAX_CALLS, MAX_WRITE_ARGUMENTS, Output},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

const INVALID: &str = "Invalid model tool call";

#[derive(Deserialize)]
struct Envelope {
    choices: Option<Vec<Choice>>,
    error: Option<serde::de::IgnoredAny>,
    usage: Option<Value>,
}
#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    index: usize,
    delta: Option<Payload>,
    message: Option<Payload>,
    finish_reason: Option<String>,
}
#[derive(Deserialize)]
struct Payload {
    content: Option<String>,
    refusal: Option<String>,
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<Fragment>>,
    function_call: Option<serde::de::IgnoredAny>,
}
#[derive(Deserialize)]
struct Fragment {
    index: Option<usize>,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<Function>,
}
#[derive(Deserialize)]
struct Function {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
pub(super) struct Decoder {
    reasoning: String,
    calls: Vec<Call>,
    refused: bool,
    pub ended: bool,
}

fn usage_tokens(usage: &Value) -> Option<u64> {
    let prompt = usage.get("prompt_tokens").and_then(Value::as_u64);
    let completion = usage.get("completion_tokens").and_then(Value::as_u64);
    let total = usage.get("total_tokens").and_then(Value::as_u64);
    let tokens = match (prompt, completion) {
        (Some(prompt), Some(completion)) => prompt.checked_add(completion).or(total),
        _ => total,
    };
    tokens.filter(|&n| n <= i64::MAX as u64)
}

fn cached_tokens(usage: &Value) -> Option<u64> {
    usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
}

fn reasoning_tokens(usage: &Value) -> Option<u64> {
    usage
        .get("completion_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .filter(|&n| n <= i64::MAX as u64)
}

impl Decoder {
    pub fn append(
        &mut self,
        data: &[u8],
        stream: bool,
        out: &mut Output,
    ) -> Result<(), &'static str> {
        if stream && data.trim_ascii() == b"[DONE]" {
            if !self.calls.is_empty() {
                return Err("Tool stream ended before finish_reason");
            }
            out.done();
            self.ended = true;
            return Ok(());
        }
        let response: Envelope =
            serde_json::from_slice(data).map_err(|_| "Invalid model response")?;
        if response.error.is_some() {
            return Err("Model provider returned an error");
        }
        if let Some(usage) = response.usage.as_ref() {
            let completion = usage
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .filter(|&n| n <= i64::MAX as u64);
            out.usage(None, completion, usage_tokens(usage));
            out.reasoning_usage(reasoning_tokens(usage));
            let input = usage.get("prompt_tokens").and_then(Value::as_u64);
            out.cache_usage(input, cached_tokens(usage));
        }
        if out.is_done() {
            return Ok(());
        }
        let choices = response.choices.ok_or("Missing model choices")?;
        if stream && choices.is_empty() {
            return Ok(());
        }
        let choice = choices
            .into_iter()
            .find(|c| c.index == 0)
            .ok_or("Missing first model choice")?;
        let payload = if stream { choice.delta } else { choice.message };
        if let Some(payload) = payload {
            if payload.function_call.is_some() {
                return Err("Legacy function_call is unsupported");
            }
            if let Some(reasoning) = payload.reasoning_content {
                out.thinking(&reasoning)?;
                self.reasoning.push_str(&reasoning);
            }
            self.refused |= payload.refusal.as_ref().is_some_and(|r| !r.is_empty());
            for part in [payload.content, payload.refusal].into_iter().flatten() {
                out.text(&part)?;
            }
            let mut seen = HashSet::new();
            for (pos, fragment) in payload
                .tool_calls
                .unwrap_or_default()
                .into_iter()
                .enumerate()
            {
                let i = if stream {
                    fragment.index.ok_or(INVALID)?
                } else {
                    pos
                };
                if i >= MAX_CALLS
                    || !seen.insert(i)
                    || fragment.kind.is_some_and(|s| s != "function")
                {
                    return Err(INVALID);
                }
                if self.calls.len() <= i {
                    self.calls.resize_with(i + 1, Call::default);
                }
                let call = &mut self.calls[i];
                if let Some(id) = fragment.id.filter(|v| !v.is_empty()) {
                    if id.len() > 128 || !call.id.is_empty() && call.id != id {
                        return Err(INVALID);
                    }
                    call.id = id;
                }
                if let Some(f) = fragment.function {
                    if let Some(name) = f.name
                        && name != call.name
                    {
                        call.name.push_str(&name);
                    }
                    if let Some(args) = f.arguments {
                        call.arguments.push_str(&args);
                    }
                    if call.arguments.len() > MAX_WRITE_ARGUMENTS {
                        return Err(CALL_TOO_LARGE);
                    }
                    if call.name.len() > 64 {
                        return Err(INVALID);
                    }
                }
            }
        } else if choice.finish_reason.is_none() {
            return Err("Missing model content");
        }
        match choice.finish_reason.as_deref() {
            Some("tool_calls") if !self.calls.is_empty() && !self.refused => {
                let calls = std::mem::take(&mut self.calls);
                if !self.reasoning.is_empty() {
                    out.replay(Value::String(std::mem::take(&mut self.reasoning)))?;
                }
                out.admit(calls)?;
                out.done();
            }
            Some("stop") if self.calls.is_empty() => out.done(),
            Some("length") => return Err("Model reached its output limit"),
            Some("content_filter") => return Err("Model response was filtered"),
            Some(_) => return Err("Unsupported or incomplete model response"),
            None if !stream && self.calls.is_empty() => out.done(),
            None => {}
        }
        Ok(())
    }
}

fn encode_message(message: &Message) -> Value {
    match message {
        Message::System(text) => json!({"role":"system","content":text}),
        Message::User(parts) => match parts.as_slice() {
            [Part::Text(text)] => json!({"role":"user","content":text}),
            _ => {
                let content = parts
                    .iter()
                    .map(|part| match part {
                        Part::Text(text) => json!({"type":"text", "text":text}),
                        Part::Image { mime, data } => {
                            let mut image = json!({"type":"image_url", "image_url":{}});
                            image["image_url"]["url"] =
                                Value::String(format!("data:{mime};base64,{data}"));
                            image
                        }
                    })
                    .collect();
                let mut item = json!({"role":"user"});
                item["content"] = Value::Array(content);
                item
            }
        },
        Message::Tool { id, content, .. } => {
            json!({"role":"tool","tool_call_id":id,"content":content})
        }
        Message::Assistant {
            text,
            calls,
            replay,
        } => {
            let mut item = json!({"role":"assistant","content":text});
            if !calls.is_empty() {
                item["tool_calls"] = Value::Array(
                    calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": {"name": call.name, "arguments": call.arguments}
                            })
                        })
                        .collect(),
                );
                if let Some(Value::String(reasoning)) = replay
                    && !reasoning.is_empty()
                {
                    item["reasoning_content"] = Value::String(reasoning.clone());
                }
            }
            item
        }
    }
}

pub(super) fn encode(
    model: &str,
    messages: &[Message],
    tools: &[Tool],
    max: Option<u64>,
    choice: bool,
    usage: bool,
) -> Value {
    // Keep the field order while moving the encoded history into the request.
    let mut body = json!({"model":model,"messages":null,"stream":true});
    body["messages"] = Value::Array(messages.iter().map(encode_message).collect());
    if let Some(max) = max {
        body["max_completion_tokens"] = json!(max);
    }
    if usage {
        body["stream_options"] = json!({"include_usage":true});
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| json!({"type":"function","function":tool}))
                .collect(),
        );
        if choice {
            body["tool_choice"] = json!("auto");
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::super::{
        registry::Protocol,
        stream::{BATCH_TOO_LARGE, Round, Segment},
    };
    use super::*;
    fn answer() -> Round {
        Round::new(Protocol::Completion, 64 * 1024)
    }
    #[test]
    fn fragmented_tools_and_reasoning_stay_out_of_visible_text() {
        let mut a = answer();
        for delta in [
            json!({"role":"assistant","content":null,"reasoning_content":"internal"}),
            json!({"tool_calls":[{"index":1,"id":"b","function":{"name":"read","arguments":"{}"}},{"index":0,"id":"a","function":{"name":"re","arguments":"{\"path\":"}}]}),
            json!({"tool_calls":[{"index":0,"function":{"name":"ad","arguments":"\"a\"}"}}]}),
        ] {
            a.append(
                json!({"choices":[{"delta":delta}]}).to_string().as_bytes(),
                true,
            )
            .unwrap();
            assert!(
                a.take_output()
                    .iter()
                    .all(|s| matches!(s, Segment::Thinking(_)))
            );
        }
        a.append(
            br#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            true,
        )
        .unwrap();
        let r = a.finish().unwrap();
        assert_eq!(r.calls[0].name, "read");
        assert_eq!(r.calls[1].id, "b");
        assert_eq!(
            encode_message(&r.assistant)["reasoning_content"],
            "internal"
        );
    }
    #[test]
    fn reject_truncated_and_malformed_calls_before_execution() {
        for (i, arguments) in [(usize::MAX, "{}"), (1, "{}"), (0, "[]"), (0, "{")] {
            let mut a = answer();
            let chunk = json!({"choices":[{"delta":{"tool_calls":[{"index":i,"id":"a","function":{"name":"edit","arguments":arguments}}]},"finish_reason":"tool_calls"}]});
            assert!(a.append(chunk.to_string().as_bytes(), true).is_err() || a.finish().is_err());
        }
        let mut a = answer();
        a.append(
            br#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a"}]}}]}"#,
            true,
        )
        .unwrap();
        assert!(a.append(b"[DONE]", true).is_err());
    }
    #[test]
    fn interleaved_reasoning_and_text_keep_frame_order() {
        let mut a = answer();
        for delta in [
            json!({"content":"one"}),
            json!({"reasoning_content":"think "}),
            json!({"reasoning_content":"more","content":"two"}),
            json!({"content":"three"}),
        ] {
            a.append(
                json!({"choices":[{"delta":delta}]}).to_string().as_bytes(),
                true,
            )
            .unwrap();
        }
        assert_eq!(
            a.take_output(),
            vec![
                Segment::Text("one".into()),
                Segment::Thinking("think more".into()),
                Segment::Text("twothree".into()),
            ]
        );
        a.append(
            br#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            true,
        )
        .unwrap();
        let r = a.finish().unwrap();
        assert_eq!(r.assistant.text(), "onetwothree");
        assert!(
            encode_message(&r.assistant)
                .get("reasoning_content")
                .is_none()
        );
    }
    #[test]
    fn json_reasoning_and_content_emit_thinking_first_and_keep_tool_reasoning() {
        let mut a = answer();
        a.append(
            br#"{"choices":[{"message":{"content":"answer","reasoning_content":"reason","tool_calls":[{"id":"a","function":{"name":"read","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
            false,
        )
        .unwrap();
        assert_eq!(
            a.take_output(),
            vec![
                Segment::Thinking("reason".into()),
                Segment::Text("answer".into()),
            ]
        );
        let r = a.finish().unwrap();
        assert_eq!(r.assistant.text(), "answer");
        assert_eq!(encode_message(&r.assistant)["reasoning_content"], "reason");
        assert_eq!(r.calls.len(), 1);
    }
    #[test]
    fn stream_usage_after_finish_supports_empty_choices_and_does_not_accumulate() {
        let mut a = answer();
        a.append(br#"{"choices":[{"delta":{"content":"ok"}}]}"#, true)
            .unwrap();
        a.append(
            br#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
            true,
        )
        .unwrap();
        a.append(
            br#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            true,
        )
        .unwrap();
        assert!(a.done() && !a.ended());
        a.append(
            br#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":25,"total_tokens":125}}"#,
            true,
        )
        .unwrap();
        a.append(
            br#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":25}}"#,
            true,
        )
        .unwrap();
        assert!(a.done() && !a.ended());
        a.append(b"[DONE]", true).unwrap();
        assert!(a.ended());
        let r = a.finish().unwrap();
        assert_eq!(r.assistant.text(), "ok");
        assert_eq!(r.context_tokens, Some(125));
    }
    #[test]
    fn usage_reads_token_sum_or_total_and_keeps_missing_values_none() {
        for (usage, expected) in [
            (
                Some(json!({"prompt_tokens": 10, "completion_tokens": 5})),
                Some(15),
            ),
            (
                Some(json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 99})),
                Some(15),
            ),
            (Some(json!({"total_tokens": 42})), Some(42)),
            (
                Some(json!({"prompt_tokens": 10, "total_tokens": 12})),
                Some(12),
            ),
            (Some(json!({"prompt_tokens": 10})), None),
            (
                Some(json!({"prompt_tokens": 10, "completion_tokens": "5"})),
                None,
            ),
            (None, None),
        ] {
            let mut a = answer();
            a.append(
                br#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                true,
            )
            .unwrap();
            if let Some(usage) = usage {
                let chunk = json!({"choices": [], "usage": usage});
                a.append(chunk.to_string().as_bytes(), true).unwrap();
            }
            a.append(b"[DONE]", true).unwrap();
            assert_eq!(a.finish().unwrap().context_tokens, expected);
        }
    }
    #[test]
    fn usage_extracts_cached_input_and_validates_it() {
        let complete = |usage: Value| {
            let mut a = answer();
            a.append(
                br#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                true,
            )
            .unwrap();
            let chunk = json!({"choices": [], "usage": usage});
            a.append(chunk.to_string().as_bytes(), true).unwrap();
            a.append(b"[DONE]", true).unwrap();
            let r = a.finish().unwrap();
            (r.input_tokens, r.cached_tokens)
        };
        assert_eq!(
            complete(json!({
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_tokens_details": {"cached_tokens": 40}
            })),
            (Some(100), Some(40))
        );
        assert_eq!(
            complete(json!({
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_cache_hit_tokens": 30
            })),
            (Some(100), Some(30))
        );
        assert_eq!(
            complete(json!({
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_cache_hit_tokens": 30,
                "prompt_tokens_details": {"cached_tokens": 0}
            })),
            (Some(100), Some(0))
        );
        assert_eq!(
            complete(json!({"prompt_tokens": 100, "completion_tokens": 20})),
            (Some(100), None)
        );
        assert_eq!(
            complete(json!({
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_tokens_details": {"cached_tokens": 101}
            })),
            (Some(100), None)
        );
        assert_eq!(
            complete(json!({
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_tokens_details": {"cached_tokens": 10000000000000000000u64}
            })),
            (Some(100), None)
        );
        assert_eq!(
            complete(json!({
                "prompt_tokens": 10000000000000000000u64,
                "completion_tokens": 20,
                "prompt_tokens_details": {"cached_tokens": 10}
            })),
            (None, None)
        );
        assert_eq!(
            complete(json!({
                "completion_tokens": 20,
                "prompt_cache_hit_tokens": 10
            })),
            (None, None)
        );
    }
    #[test]
    fn streaming_usage_updates_cache_snapshot_without_accumulating() {
        let mut a = answer();
        a.append(
            br#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
            true,
        )
        .unwrap();
        for usage in [
            json!({"prompt_tokens": 100, "completion_tokens": 20, "prompt_tokens_details": {"cached_tokens": 40}}),
            json!({"prompt_tokens": 100, "completion_tokens": 20, "prompt_tokens_details": {"cached_tokens": 40}}),
        ] {
            let chunk = json!({"choices": [], "usage": usage});
            a.append(chunk.to_string().as_bytes(), true).unwrap();
        }
        a.append(b"[DONE]", true).unwrap();
        let r = a.finish().unwrap();
        assert_eq!(r.context_tokens, Some(120));
        assert_eq!(r.input_tokens, Some(100));
        assert_eq!(r.cached_tokens, Some(40));
    }
    #[test]
    fn usage_extracts_completion_and_reasoning_tokens_without_double_counting() {
        let complete = |usage: Option<Value>| {
            let mut a = answer();
            a.append(
                br#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                true,
            )
            .unwrap();
            if let Some(usage) = usage {
                let chunk = json!({"choices": [], "usage": usage});
                a.append(chunk.to_string().as_bytes(), true).unwrap();
            }
            a.append(b"[DONE]", true).unwrap();
            let r = a.finish().unwrap();
            (r.context_tokens, r.output_tokens, r.reasoning_tokens)
        };
        assert_eq!(
            complete(Some(json!({
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "completion_tokens_details": {"reasoning_tokens": 3}
            }))),
            (Some(15), Some(5), Some(3))
        );
        assert_eq!(
            complete(Some(json!({"prompt_tokens": 10, "completion_tokens": 5}))),
            (Some(15), Some(5), None)
        );
        assert_eq!(complete(None), (None, None, None));
        assert_eq!(
            complete(Some(json!({"prompt_tokens": 10, "completion_tokens": -5}))),
            (None, None, None)
        );
        assert_eq!(
            complete(Some(json!({
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "completion_tokens_details": {"reasoning_tokens": 6}
            }))),
            (Some(15), Some(5), None)
        );
        assert_eq!(
            complete(Some(json!({
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "completion_tokens_details": {"reasoning_tokens": 10000000000000000000u64}
            }))),
            (Some(15), Some(5), None)
        );
        assert_eq!(
            complete(Some(json!({
                "prompt_tokens": 10,
                "completion_tokens": 10000000000000000000u64,
                "completion_tokens_details": {"reasoning_tokens": 3}
            }))),
            (None, None, None)
        );
        // Usage can span frames. Each counter is a snapshot, not a delta.
        let mut a = answer();
        a.append(
            br#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
            true,
        )
        .unwrap();
        a.append(
            br#"{"choices":[],"usage":{"completion_tokens_details":{"reasoning_tokens":2}}}"#,
            true,
        )
        .unwrap();
        for _ in 0..2 {
            a.append(
                br#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
                true,
            )
            .unwrap();
        }
        a.append(br#"{"choices":[],"usage":{"total_tokens":15}}"#, true)
            .unwrap();
        a.append(b"[DONE]", true).unwrap();
        let r = a.finish().unwrap();
        assert_eq!(r.context_tokens, Some(15));
        assert_eq!(r.output_tokens, Some(5));
        assert_eq!(r.reasoning_tokens, Some(2));
    }
    #[test]
    fn json_response_reads_usage_and_missing_usage_stays_none() {
        for (usage, expected) in [
            (
                Some(json!({"prompt_tokens": 12, "completion_tokens": 3})),
                Some(15),
            ),
            (Some(json!({"total_tokens": 20})), Some(20)),
            (None, None),
        ] {
            let mut a = answer();
            let mut response = json!({
                "choices": [{"message": {"content": "answer"}, "finish_reason": "stop"}],
            });
            if let Some(usage) = usage {
                response["usage"] = usage;
            }
            a.append(response.to_string().as_bytes(), false).unwrap();
            assert_eq!(a.finish().unwrap().context_tokens, expected);
        }
    }
    #[test]
    fn each_completion_keeps_only_its_own_usage() {
        let complete = |usage: Value| {
            let mut a = answer();
            a.append(
                br#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                true,
            )
            .unwrap();
            let chunk = json!({"choices": [], "usage": usage});
            a.append(chunk.to_string().as_bytes(), true).unwrap();
            a.append(b"[DONE]", true).unwrap();
            a.finish().unwrap().context_tokens
        };
        assert_eq!(
            complete(json!({"prompt_tokens": 10, "completion_tokens": 2})),
            Some(12)
        );
        assert_eq!(
            complete(json!({"prompt_tokens": 20, "completion_tokens": 4})),
            Some(24)
        );
    }
    #[test]
    fn validates_tool_size_by_name_and_batch_after_aggregation() {
        let args = json!({"path": "a.txt", "content": "x".repeat(100 * 1024)}).to_string();
        let mut a = answer();
        let chunk = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"write","arguments":args}}]},"finish_reason":"tool_calls"}]});
        a.append(chunk.to_string().as_bytes(), true).unwrap();
        let r = a.finish().unwrap();
        assert_eq!(r.calls.len(), 1);
        assert_eq!(r.calls[0].name, "write");

        let args = json!({"path": "a.txt", "content": "x".repeat(64 * 1024)}).to_string();
        let mut a = answer();
        let chunk = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":args}}]},"finish_reason":"tool_calls"}]});
        assert_eq!(
            a.append(chunk.to_string().as_bytes(), true).unwrap_err(),
            CALL_TOO_LARGE
        );

        let mut a = answer();
        let chunk = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"write","arguments":"x".repeat(MAX_WRITE_ARGUMENTS + 1)}}]},"finish_reason":"tool_calls"}]});
        assert_eq!(
            a.append(chunk.to_string().as_bytes(), true).unwrap_err(),
            CALL_TOO_LARGE
        );

        let args = json!({"path": "a.txt", "content": "x".repeat(1536 * 1024)}).to_string();
        let calls: Vec<Value> = (0..3)
            .map(|i| json!({"index": i, "id": format!("c{i}"), "function": {"name": "write", "arguments": &args}}))
            .collect();
        let mut a = answer();
        let chunk =
            json!({"choices":[{"delta":{"tool_calls": calls},"finish_reason":"tool_calls"}]});
        assert_eq!(
            a.append(chunk.to_string().as_bytes(), true).unwrap_err(),
            BATCH_TOO_LARGE
        );
    }
    #[test]
    fn restored_tool_groups_pair_with_results_with_and_without_replay() {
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
        let tail = || {
            vec![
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
            ]
        };
        let mut same = vec![Message::Assistant {
            text: "calling".into(),
            calls: calls.clone(),
            replay: Some(json!("plan")),
        }];
        same.extend(tail());
        let body = encode("m", &same, &[], None, false, false);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["content"], "calling");
        assert_eq!(messages[0]["reasoning_content"], "plan");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call-1");
        assert_eq!(messages[0]["tool_calls"][1]["id"], "call-2");
        assert_eq!(
            messages[1],
            json!({"role":"tool","tool_call_id":"call-1","content":"one"})
        );
        assert_eq!(
            messages[2],
            json!({"role":"tool","tool_call_id":"call-2","content":"two"})
        );

        let mut cross = vec![Message::Assistant {
            text: "calling".into(),
            calls: calls.clone(),
            replay: None,
        }];
        cross.extend(tail());
        let body = encode("m", &cross, &[], None, false, false);
        let messages = body["messages"].as_array().unwrap();
        assert!(messages[0].get("reasoning_content").is_none());
        assert_eq!(messages[0]["content"], "calling");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call-1");
        assert_eq!(messages[0]["tool_calls"][1]["id"], "call-2");
        assert_eq!(messages[1]["tool_call_id"], "call-1");
        assert_eq!(messages[2]["tool_call_id"], "call-2");

        let foreign = vec![Message::Assistant {
            text: "calling".into(),
            calls,
            replay: Some(json!([{"type":"thinking","signature":"opaque"}])),
        }];
        let body = encode("m", &foreign, &[], None, false, false);
        assert!(body["messages"][0].get("reasoning_content").is_none());
        assert!(!body.to_string().contains("opaque"));
        assert_eq!(body["messages"][0]["tool_calls"][0]["id"], "call-1");
    }
}
