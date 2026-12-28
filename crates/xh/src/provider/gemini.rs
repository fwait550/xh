//! Google Gemini native streamGenerateContent protocol: request encoding plus
//! SSE and complete-response decoding.
use super::{
    message::{Call, Message, Part, Tool},
    stream::{CALL_TOO_LARGE, MAX_WRITE_ARGUMENTS, Output},
};
use serde_json::{Value, json};

const INVALID: &str = "Invalid model response";
const INVALID_CALL: &str = "Invalid model tool call";

pub(super) fn encode(
    _model: &str,
    messages: &[Message],
    tools: &[Tool],
    max: Option<u64>,
    send_choice: bool,
) -> Result<Value, &'static str> {
    let mut system = Vec::new();
    let mut contents = Vec::new();
    for message in messages {
        match message {
            Message::System(text) if !text.is_empty() => system.push(text.as_str()),
            Message::System(_) => {}
            Message::User(parts) => {
                let parts = parts
                    .iter()
                    .map(|part| match part {
                        Part::Text(text) => json!({"text": text}),
                        Part::Image { mime, data } => json!({
                            "inlineData": {"mimeType": mime, "data": data},
                        }),
                    })
                    .collect();
                push_content(&mut contents, "user", parts)?;
            }
            Message::Assistant {
                text,
                calls,
                replay,
            } => {
                // Place an initial compaction summary with the first user prompt.
                let role = if contents.is_empty() && replay.is_none() && calls.is_empty() {
                    "user"
                } else {
                    "model"
                };
                let parts = assistant_parts(text, calls, replay.as_ref())?;
                push_content(&mut contents, role, parts)?;
            }
            Message::Tool {
                id,
                name,
                content,
                is_error,
            } => {
                let response = if *is_error {
                    json!({"error": content})
                } else {
                    json!({"result": content})
                };
                let part = json!({
                    "functionResponse": {"id": id, "name": name, "response": response},
                });
                push_content(&mut contents, "user", vec![part])?;
            }
        }
    }
    let mut body = json!({"contents": Value::Null});
    body["contents"] = Value::Array(contents);
    if !system.is_empty() {
        body["systemInstruction"] = json!({"parts": [{"text": system.join("\n\n")}]});
    }
    if let Some(max) = max {
        if max == 0 || max > i64::MAX as u64 {
            return Err("Invalid output token limit");
        }
        body["generationConfig"] = json!({"maxOutputTokens": max});
    }
    if !tools.is_empty() {
        body["tools"] = json!([{
            "functionDeclarations": tools.iter().map(|tool| json!({
                "name": tool.name,
                "description": tool.description,
                "parametersJsonSchema": tool.parameters,
            })).collect::<Vec<_>>(),
        }]);
        if send_choice {
            body["toolConfig"] = json!({"functionCallingConfig": {"mode": "AUTO"}});
        }
    }
    Ok(body)
}

fn push_content(
    contents: &mut Vec<Value>,
    role: &str,
    parts: Vec<Value>,
) -> Result<(), &'static str> {
    if parts.is_empty() {
        return Err("Empty model message");
    }
    if let Some(last) = contents.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
    {
        last["parts"].as_array_mut().ok_or(INVALID)?.extend(parts);
    } else {
        let mut message = json!({"role": role});
        message["parts"] = Value::Array(parts);
        contents.push(message);
    }
    Ok(())
}

fn call_part(call: &Call) -> Result<Value, &'static str> {
    let args: Value = serde_json::from_str(&call.arguments).map_err(|_| INVALID_CALL)?;
    if !args.is_object() {
        return Err(INVALID_CALL);
    }
    Ok(json!({
        "functionCall": {"id": call.id, "name": call.name, "args": args},
    }))
}

fn valid_replay_part(part: &Value) -> bool {
    let Some(object) = part.as_object() else {
        return false;
    };
    if object.contains_key("functionResponse") {
        return false;
    }
    if !object.contains_key("text")
        && !object.contains_key("functionCall")
        && !object.contains_key("thoughtSignature")
    {
        return false;
    }
    if object
        .get("thoughtSignature")
        .is_some_and(|signature| signature.as_str().is_none_or(str::is_empty))
    {
        return false;
    }
    if object
        .get("thought")
        .is_some_and(|thought| !thought.is_boolean())
    {
        return false;
    }
    if object.get("text").is_some_and(|text| !text.is_string()) {
        return false;
    }
    if object.get("functionCall").is_some_and(|call| {
        !call.as_object().is_some_and(|call| {
            call.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty())
                && call
                    .get("id")
                    .is_none_or(|id| id.as_str().is_some_and(|id| !id.is_empty()))
                && call.get("args").is_none_or(Value::is_object)
        })
    }) {
        return false;
    }
    true
}

fn assistant_parts(
    text: &str,
    calls: &[Call],
    replay: Option<&Value>,
) -> Result<Vec<Value>, &'static str> {
    if let Some(replay) = replay {
        let parts = replay.as_array().ok_or("Invalid assistant replay")?;
        if parts.is_empty() || parts.iter().any(|part| !valid_replay_part(part)) {
            return Err("Invalid assistant replay");
        }
        return Ok(parts.clone());
    }
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(json!({"text": text}));
    }
    for call in calls {
        parts.push(call_part(call)?);
    }
    if parts.is_empty() {
        Err("Empty model message")
    } else {
        Ok(parts)
    }
}

#[derive(Default)]
pub(super) struct Decoder {
    calls: Vec<Call>,
    parts: Vec<Value>,
    input_tokens: Option<u64>,
    candidates_tokens: Option<u64>,
    thoughts_tokens: Option<u64>,
    total_tokens: Option<u64>,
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
        let event = event.as_object().ok_or(INVALID)?;
        if event.get("error").is_some_and(|error| !error.is_null()) {
            return Err("Model provider returned an error");
        }
        let blocked = event
            .get("promptFeedback")
            .and_then(|feedback| feedback.get("blockReason"))
            .and_then(Value::as_str)
            .is_some_and(|reason| !reason.is_empty() && reason != "BLOCK_REASON_UNSPECIFIED");
        if blocked {
            return Err("Model response was filtered");
        }
        if let Some(usage) = event.get("usageMetadata") {
            self.read_usage(usage);
        }
        let candidates = match event.get("candidates") {
            Some(Value::Array(candidates)) => candidates.as_slice(),
            None | Some(Value::Null) => &[],
            Some(_) => return Err(INVALID),
        };
        if candidates.is_empty() {
            return if stream {
                Ok(())
            } else {
                Err("Missing model choices")
            };
        }
        let candidate = candidates
            .iter()
            .find(|candidate| candidate.get("index").and_then(Value::as_u64).unwrap_or(0) == 0)
            .ok_or("Missing first model choice")?
            .as_object()
            .ok_or(INVALID)?;
        if let Some(content) = candidate
            .get("content")
            .filter(|content| !content.is_null())
        {
            let content = content.as_object().ok_or(INVALID)?;
            if let Some(parts) = content.get("parts") {
                for part in parts.as_array().ok_or(INVALID)? {
                    self.ingest_part(part, out)?;
                }
            }
        }
        let finish = match candidate.get("finishReason") {
            None | Some(Value::Null) => None,
            Some(Value::String(reason))
                if matches!(reason.as_str(), "" | "FINISH_REASON_UNSPECIFIED") =>
            {
                None
            }
            Some(Value::String(reason)) => Some(reason.as_str()),
            Some(_) => return Err(INVALID),
        };
        match finish {
            None if stream => Ok(()),
            None => Err("Missing model stop reason"),
            Some("STOP") => self.finish(out),
            Some("MAX_TOKENS") => Err("Model reached its output limit"),
            Some(
                "SAFETY"
                | "RECITATION"
                | "BLOCKLIST"
                | "PROHIBITED_CONTENT"
                | "SPII"
                | "IMAGE_SAFETY"
                | "IMAGE_PROHIBITED_CONTENT"
                | "IMAGE_RECITATION",
            ) => Err("Model response was filtered"),
            Some(_) => Err("Unsupported or incomplete model response"),
        }
    }

    fn ingest_part(&mut self, part: &Value, out: &mut Output) -> Result<(), &'static str> {
        let part = part.as_object().ok_or(INVALID)?;
        let text = part.get("text").and_then(Value::as_str);
        let thought = part
            .get("thought")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let signature = match part.get("thoughtSignature") {
            None | Some(Value::Null) => None,
            Some(Value::String(signature)) if !signature.is_empty() => Some(signature.as_str()),
            Some(Value::String(_)) => None,
            Some(_) => return Err(INVALID),
        };
        if let Some(function) = part.get("functionCall").filter(|value| !value.is_null()) {
            if text.is_some_and(|text| !text.is_empty()) || thought {
                return Err(INVALID);
            }
            let (call, args) = parse_call(function)?;
            let mut replay = json!({
                "functionCall": {"id": call.id, "name": call.name, "args": args},
            });
            if let Some(signature) = signature {
                replay["thoughtSignature"] = json!(signature);
            }
            self.calls.push(call);
            return self.push_replay(replay);
        }
        if let Some(text) = text
            && !text.is_empty()
        {
            if thought {
                out.thinking(text)?;
            } else {
                out.text(text)?;
            }
        }
        if !text.is_some_and(|text| !text.is_empty()) && signature.is_none() {
            return Ok(());
        }
        let mut replay = json!({"text": text.unwrap_or_default()});
        if thought {
            replay["thought"] = json!(true);
        }
        if let Some(signature) = signature {
            replay["thoughtSignature"] = json!(signature);
        }
        self.push_replay(replay)
    }

    fn push_replay(&mut self, part: Value) -> Result<(), &'static str> {
        if let Some(last) = self.parts.last_mut()
            && merge_replay(last, &part)
        {
            return Ok(());
        }
        self.parts.push(part);
        Ok(())
    }

    fn read_usage(&mut self, usage: &Value) {
        let token = |key: &str| {
            usage
                .get(key)
                .and_then(Value::as_u64)
                .filter(|&n| n <= i64::MAX as u64)
        };
        if let Some(n) = token("promptTokenCount") {
            self.input_tokens = Some(n);
        }
        if usage.get("candidatesTokenCount").is_some() {
            self.candidates_tokens = token("candidatesTokenCount");
        }
        if usage.get("thoughtsTokenCount").is_some() {
            self.thoughts_tokens = token("thoughtsTokenCount");
        }
        if let Some(n) = token("totalTokenCount") {
            self.total_tokens = Some(n);
        }
    }

    fn finish(&mut self, out: &mut Output) -> Result<(), &'static str> {
        if self.done {
            return Ok(());
        }
        let calls = std::mem::take(&mut self.calls);
        if !self.parts.is_empty() {
            out.replay(Value::Array(std::mem::take(&mut self.parts)))?;
        }
        out.admit(calls)?;
        let output_tokens = if self.candidates_tokens.is_some() || self.thoughts_tokens.is_some() {
            self.candidates_tokens
                .unwrap_or(0)
                .checked_add(self.thoughts_tokens.unwrap_or(0))
                .filter(|&n| n <= i64::MAX as u64)
        } else {
            None
        };
        if self.input_tokens.is_some() || output_tokens.is_some() || self.total_tokens.is_some() {
            out.usage(self.input_tokens, output_tokens, self.total_tokens);
        }
        out.reasoning_usage(self.thoughts_tokens);
        out.done();
        self.done = true;
        Ok(())
    }
}

fn parse_call(value: &Value) -> Result<(Call, Value), &'static str> {
    let value = value.as_object().ok_or(INVALID_CALL)?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .ok_or(INVALID_CALL)?;
    let args = match value.get("args") {
        None | Some(Value::Null) => json!({}),
        Some(args @ Value::Object(_)) => args.clone(),
        Some(_) => return Err(INVALID_CALL),
    };
    let id = match value.get("id") {
        None | Some(Value::Null) => crate::new_id(),
        Some(Value::String(id)) if id.is_empty() => crate::new_id(),
        Some(Value::String(id)) => id.clone(),
        Some(_) => return Err(INVALID_CALL),
    };
    let arguments = serde_json::to_string(&args).map_err(|_| INVALID_CALL)?;
    if arguments.len() > MAX_WRITE_ARGUMENTS {
        return Err(CALL_TOO_LARGE);
    }
    Ok((
        Call {
            id,
            name: name.to_owned(),
            arguments,
        },
        args,
    ))
}

fn merge_replay(previous: &mut Value, next: &Value) -> bool {
    let Some(previous) = previous.as_object_mut() else {
        return false;
    };
    let Some(next) = next.as_object() else {
        return false;
    };
    if previous.contains_key("functionCall")
        || next.contains_key("functionCall")
        || previous.contains_key("thoughtSignature")
        || (previous.get("thought").and_then(Value::as_bool) == Some(true))
            != (next.get("thought").and_then(Value::as_bool) == Some(true))
    {
        return false;
    }
    if let Some(text) = next.get("text").and_then(Value::as_str) {
        match previous.get_mut("text") {
            Some(Value::String(existing)) => existing.push_str(text),
            _ => {
                previous.insert("text".into(), Value::String(text.to_owned()));
            }
        }
    }
    if let Some(signature) = next.get("thoughtSignature") {
        previous.insert("thoughtSignature".into(), signature.clone());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::stream::BATCH_TOO_LARGE;

    fn call(id: &str, name: &str, arguments: &str) -> Call {
        Call {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    fn chunk(parts: Value) -> Value {
        json!({"candidates":[{"index":0,"content":{"role":"model","parts":parts}}]})
    }

    fn complete(parts: Value, reason: &str, usage: Option<Value>) -> Value {
        let mut value = json!({
            "candidates":[{"index":0,"content":{"role":"model","parts":parts},"finishReason":reason}]
        });
        if let Some(usage) = usage {
            value["usageMetadata"] = usage;
        }
        value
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
    fn encodes_requests_and_replays_without_duplicating_calls() {
        let messages = [
            Message::System("first".into()),
            Message::System("second".into()),
            Message::User(vec![
                Part::Text("look".into()),
                Part::Image {
                    mime: "image/png".into(),
                    data: "aGVsbG8=".into(),
                },
            ]),
            Message::Assistant {
                text: "calling".into(),
                calls: vec![call("call_1", "read", r#"{"path":"a"}"#)],
                replay: None,
            },
            Message::Tool {
                id: "call_1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
            },
            Message::Tool {
                id: "call_2".into(),
                name: "read".into(),
                content: "bad".into(),
                is_error: true,
            },
        ];
        let tools = [Tool {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}),
        }];
        let body = encode("gemini-test", &messages, &tools, Some(2048), true).unwrap();
        assert!(body.get("model").is_none());
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            "first\n\nsecond"
        );
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 2048);
        assert_eq!(body["toolConfig"]["functionCallingConfig"]["mode"], "AUTO");
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["additionalProperties"],
            false
        );
        assert!(
            body["tools"][0]["functionDeclarations"][0]
                .get("parameters")
                .is_none()
        );
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[0]["parts"][0], json!({"text":"look"}));
        assert_eq!(contents[0]["parts"][1]["inlineData"]["data"], "aGVsbG8=");
        assert_eq!(
            contents[1]["parts"][1]["functionCall"]["args"],
            json!({"path":"a"})
        );
        assert_eq!(contents[2]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["response"],
            json!({"result":"ok"})
        );
        assert_eq!(
            contents[2]["parts"][1]["functionResponse"]["response"],
            json!({"error":"bad"})
        );
        let plain = encode("m", &messages, &tools, None, false).unwrap();
        assert!(plain.get("generationConfig").is_none() && plain.get("toolConfig").is_none());
        let bare = encode("m", &messages, &[], None, true).unwrap();
        assert!(bare.get("tools").is_none() && bare.get("toolConfig").is_none());
        assert!(encode("m", &messages, &tools, Some(0), true).is_err());

        let replay = json!([
            {"thought":true,"text":"plan","thoughtSignature":"sig-thought"},
            {"functionCall":{"id":"call_1","name":"read","args":{"path":"a"}},"thoughtSignature":"sig-call"}
        ]);
        let assistant = [Message::Assistant {
            text: "answer".into(),
            calls: vec![call("call_1", "read", r#"{"path":"a"}"#)],
            replay: Some(replay.clone()),
        }];
        let body = encode("m", &assistant, &[], None, false).unwrap();
        assert_eq!(body["contents"][0]["parts"], replay);
        assert!(encode("m", &[Message::assistant("")], &[], None, false).is_err());
    }

    #[test]
    fn decodes_stream_json_signatures_usage_and_ids() {
        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        feed(
            &mut decoder,
            &mut out,
            [
                chunk(json!([{"text":"plan","thought":true,"thoughtSignature":"sig"}])),
                chunk(json!([{"text":"Hi "}])),
                chunk(json!([{"text":"there"}])),
                chunk(
                    json!([{"functionCall":{"name":"read","args":{"path":"a.txt"}},"thoughtSignature":"sig-call"}]),
                ),
            ],
            true,
        );
        assert_eq!(out.text, "Hi there");
        assert!(out.calls.is_empty() && !out.is_done());
        feed(
            &mut decoder,
            &mut out,
            [complete(
                json!([]),
                "STOP",
                Some(
                    json!({"promptTokenCount":10,"candidatesTokenCount":5,"thoughtsTokenCount":2,"totalTokenCount":15}),
                ),
            )],
            true,
        );
        assert!(out.is_done() && out.context_tokens == Some(15));
        assert_eq!(out.calls.len(), 1);
        let call = &out.calls[0];
        assert!(!call.id.is_empty());
        assert_eq!(
            (call.name.as_str(), call.arguments.as_str()),
            ("read", r#"{"path":"a.txt"}"#)
        );
        let parts = out.replay.as_ref().unwrap().as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["thought"], true);
        assert_eq!(parts[0]["thoughtSignature"], "sig");
        assert_eq!(parts[1], json!({"text":"Hi there"}));
        assert_eq!(parts[2]["thoughtSignature"], "sig-call");
        assert_eq!(parts[2]["functionCall"]["id"], call.id);

        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        let response = complete(
            json!([
                {"text":"think","thought":true,"thoughtSignature":"sig-t"},
                {"functionCall":{"id":"fc_1","name":"read","args":{"path":"b"}},"thoughtSignature":"sig-c"},
                {"functionCall":{"name":"write","args":{}}}
            ]),
            "STOP",
            Some(json!({"promptTokenCount":3,"candidatesTokenCount":2,"thoughtsTokenCount":4})),
        );
        feed(&mut decoder, &mut out, [response], false);
        assert!(out.is_done() && out.calls.len() == 2 && out.context_tokens == Some(9));
        assert_eq!(out.calls[0].id, "fc_1");
        assert!(!out.calls[1].id.is_empty() && out.calls[0].id != out.calls[1].id);
        assert_eq!(out.text, "");
        let replay = out.replay.unwrap();
        assert_eq!(replay.as_array().unwrap().len(), 3);
        assert_eq!(replay[0]["thought"], true);
        assert_eq!(replay[1]["thoughtSignature"], "sig-c");
        assert_eq!(replay[2]["functionCall"]["id"], out.calls[1].id);

        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        feed(
            &mut decoder,
            &mut out,
            [
                chunk(json!([{"text":"hello"}])),
                complete(
                    json!([{"text":"","thoughtSignature":"sig-last"}]),
                    "STOP",
                    None,
                ),
            ],
            true,
        );
        assert_eq!(
            out.replay,
            Some(json!([{"text":"hello","thoughtSignature":"sig-last"}]))
        );
        feed(
            &mut decoder,
            &mut out,
            [chunk(json!([{"text":"late"}]))],
            true,
        );
        assert_eq!(out.text, "hello");
    }

    #[test]
    fn usage_extracts_candidates_thoughts_and_rejects_invalid_values() {
        let complete = |usage: Option<Value>| {
            let (mut decoder, mut out) = (Decoder::default(), Output::default());
            feed(
                &mut decoder,
                &mut out,
                [complete(json!([{"text":"ok"}]), "STOP", usage)],
                false,
            );
            (out.context_tokens, out.output_tokens, out.reasoning_tokens)
        };
        assert_eq!(
            complete(Some(json!({
                "promptTokenCount": 10,
                "candidatesTokenCount": 5,
                "thoughtsTokenCount": 2,
                "totalTokenCount": 17
            }))),
            (Some(17), Some(7), Some(2))
        );
        assert_eq!(
            complete(Some(json!({
                "promptTokenCount": 10,
                "candidatesTokenCount": 5
            }))),
            (Some(15), Some(5), None)
        );
        assert_eq!(
            complete(Some(json!({
                "promptTokenCount": 10,
                "thoughtsTokenCount": 3
            }))),
            (Some(13), Some(3), Some(3))
        );
        assert_eq!(complete(None), (None, None, None));
        assert_eq!(
            complete(Some(json!({
                "promptTokenCount": 10,
                "candidatesTokenCount": -5,
                "thoughtsTokenCount": 2
            }))),
            (Some(12), Some(2), Some(2))
        );
        assert_eq!(
            complete(Some(json!({
                "promptTokenCount": 10,
                "candidatesTokenCount": 5,
                "thoughtsTokenCount": 10000000000000000000u64
            }))),
            (Some(15), Some(5), None)
        );
        assert_eq!(
            complete(Some(json!({
                "promptTokenCount": 10,
                "candidatesTokenCount": 10000000000000000000u64,
                "thoughtsTokenCount": 2
            }))),
            (Some(12), Some(2), Some(2))
        );

        // Streaming usage split across frames keeps both fields.
        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        feed(
            &mut decoder,
            &mut out,
            [
                json!({"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]}}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5}}),
                json!({"candidates":[{"finishReason":"STOP","content":{"role":"model","parts":[{"text":""}]}}],"usageMetadata":{"thoughtsTokenCount":2,"totalTokenCount":17}}),
            ],
            true,
        );
        assert!(out.is_done());
        assert_eq!(out.context_tokens, Some(17));
        assert_eq!(out.output_tokens, Some(7));
        assert_eq!(out.reasoning_tokens, Some(2));
    }

    #[test]
    fn rejects_truncated_failed_malformed_and_unbounded_responses() {
        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        decoder
            .append(
                &chunk(json!([{"functionCall":{"name":"edit","args":{}}}])),
                true,
                &mut out,
            )
            .unwrap();
        assert!(
            decoder
                .append(&complete(json!([]), "MAX_TOKENS", None), true, &mut out)
                .is_err()
        );
        assert!(out.calls.is_empty() && !out.is_done());
        assert!(
            Decoder::default()
                .append(
                    &complete(
                        json!([{"functionCall":{"name":"read","args":[]}}]),
                        "STOP",
                        None
                    ),
                    true,
                    &mut Output::default()
                )
                .is_err()
        );
        assert!(
            Decoder::default()
                .append(
                    &json!({"promptFeedback":{"blockReason":"SAFETY"}}),
                    true,
                    &mut Output::default()
                )
                .is_err()
        );
        assert!(
            Decoder::default()
                .append(
                    &json!({"error":{"message":"bad"}}),
                    true,
                    &mut Output::default()
                )
                .is_err()
        );
        let mut out = Output::default();
        assert!(
            Decoder::default()
                .append(&chunk(json!([{"text":"x"}])), false, &mut out)
                .is_err()
        );
        assert!(!out.is_done());
        let mut out = Output::default();
        assert!(
            Decoder::default()
                .append(
                    &complete(json!([{"text":"x"}]), "SAFETY", None),
                    true,
                    &mut out
                )
                .is_err()
        );
        assert!(!out.is_done());
        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        assert!(
            decoder
                .append(
                    &chunk(json!([{"text":"x".repeat(70*1024)}])),
                    true,
                    &mut out
                )
                .is_err()
        );
    }

    #[test]
    fn validates_write_limits_batches_and_reasoning_signature() {
        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        let args = json!({"path": "a.txt", "content": "x".repeat(100 * 1024)});
        feed(
            &mut decoder,
            &mut out,
            [complete(
                json!([{"functionCall": {"id": "c1", "name": "write", "args": args}, "thoughtSignature": "sig-write"}]),
                "STOP",
                None,
            )],
            true,
        );
        assert_eq!(out.calls.len(), 1);
        assert_eq!(out.calls[0].name, "write");
        assert_eq!(
            out.replay.as_ref().unwrap()[0]["thoughtSignature"],
            "sig-write"
        );

        let args = json!({"path": "a.txt", "content": "x".repeat(64 * 1024)});
        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        assert_eq!(
            decoder
                .append(
                    &complete(
                        json!([{"functionCall": {"id": "c1", "name": "read", "args": args}}]),
                        "STOP",
                        None,
                    ),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            CALL_TOO_LARGE
        );
        assert!(out.calls.is_empty());

        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        assert_eq!(
            decoder
                .append(
                    &chunk(json!([{
                        "functionCall": {"name": "write", "args": {"content": "x".repeat(MAX_WRITE_ARGUMENTS + 1)}}
                    }])),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            CALL_TOO_LARGE
        );

        let args = json!({"path": "a.txt", "content": "x".repeat(1536 * 1024)});
        let parts: Vec<Value> = (0..3)
            .map(|i| json!({"functionCall": {"id": format!("c{i}"), "name": "write", "args": &args}}))
            .collect();
        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        assert_eq!(
            decoder
                .append(&complete(json!(parts), "STOP", None), true, &mut out)
                .unwrap_err(),
            BATCH_TOO_LARGE
        );
        assert!(out.calls.is_empty());

        let (mut decoder, mut out) = (Decoder::default(), Output::default());
        assert_eq!(
            decoder
                .append(
                    &chunk(json!([{"text": "hi", "thoughtSignature": 7}])),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            INVALID
        );

        for replay in [
            json!([{"functionResponse": {"id": "c1", "name": "read", "response": {"result": "x"}}}]),
            json!([{"text": "plan", "thought": true, "thoughtSignature": ""}]),
            json!([{"text": "plan", "thoughtSignature": 7}]),
            json!([{"opaque": "field"}]),
            json!([{}]),
            json!([{"functionCall": {"id": "", "name": "read", "args": {}}}]),
            json!([{"functionCall": {"name": "", "args": {}}}]),
        ] {
            let assistant = Message::Assistant {
                text: "answer".into(),
                calls: Vec::new(),
                replay: Some(replay),
            };
            assert_eq!(
                encode("m", &[assistant], &[], None, false).unwrap_err(),
                "Invalid assistant replay"
            );
        }
    }
}
