//! One bounded HTTP exchange shared by the agent, workers and compactor.
use super::{
    Output, Remote, anthropic, completion, gemini,
    message::{Message, Tool},
    registry::Protocol,
    responses,
    sse::Decoder,
    stream::{Completion, Round, Segment},
};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::Value;
use tokio::sync::mpsc;

#[derive(Clone, Copy)]
pub(super) enum Destination<'a> {
    Parent(&'a mpsc::Sender<Output>),
    Child(Option<&'a crate::store::feed::Run>),
    Silent,
}

const MAX_JSON: usize = 10 * 1024 * 1024;

fn network_error(e: reqwest::Error) -> String {
    if e.is_timeout() {
        "Model request timed out"
    } else if e.is_connect() {
        "Cannot connect to provider, check the address and TLS settings"
    } else {
        "Connection to model provider was interrupted"
    }
    .into()
}

impl Remote {
    pub(super) async fn request(
        &self,
        messages: &[Message],
        tools: &[Tool],
        tx: Destination<'_>,
        budget: &mut usize,
        meter: Option<&crate::metrics::Meter>,
    ) -> Result<Completion, String> {
        let connection = self.connection();
        let body = self.request_body(messages, tools)?;
        let encoded = serde_json::to_vec(&body).map_err(|_| "Cannot encode model request")?;
        let bytes = encoded.len();
        let request = self
            .client
            .post(&self.route.endpoint)
            .headers(
                connection
                    .headers
                    .clone()
                    .ok_or("Missing provider credentials")?,
            )
            .header(ACCEPT, "text/event-stream, application/json")
            .header(CONTENT_TYPE, "application/json")
            .body(encoded);
        // One atomic admission for the whole turn, including concurrent workers.
        let attempt = meter
            .map(|m| m.request(matches!(tx, Destination::Child(_)), bytes))
            .transpose()?;
        let mut response = request.send().await.map_err(network_error)?;
        let code = response.status();
        if !code.is_success() {
            // A provider's URL, error body or custom status text may contain secrets.
            let reason = match code.as_u16() {
                401 | 403 => "check the API key and model access",
                404 => "check provider.base_url and model",
                429 => "rate limit or quota exceeded",
                300..=399 => "redirects are disabled",
                _ => "request rejected",
            };
            return Err(format!("Model HTTP {} · {reason}", code.as_u16()));
        }
        let json = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
            });
        let mut answer = Round::new(connection.definition.protocol, *budget);
        if json {
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(network_error)? {
                if bytes.len() + chunk.len() > MAX_JSON {
                    return Err("Model JSON response too large".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            let result = answer.append(&bytes, false);
            forward(&mut answer, tx).await?;
            result?;
        } else {
            let mut decoder = Decoder::default();
            // Some compatible endpoints leave the stream open after finish_reason.
            // Wait briefly for the usage trailer without holding a completed tool call.
            let mut trailer_deadline = None;
            loop {
                let chunk = if let Some(until) = trailer_deadline {
                    match tokio::time::timeout_at(until, response.chunk()).await {
                        Ok(Ok(chunk)) => chunk,
                        Ok(Err(_)) | Err(_) => break,
                    }
                } else {
                    response.chunk().await.map_err(network_error)?
                };
                let Some(chunk) = chunk else { break };
                let result = decoder.feed(&chunk, |data| answer.append(data, true));
                forward(&mut answer, tx).await?;
                result?;
                if answer.ended() {
                    break;
                }
                if answer.done() && trailer_deadline.is_none() {
                    trailer_deadline =
                        Some(tokio::time::Instant::now() + std::time::Duration::from_secs(1));
                }
            }
        }
        *budget = answer.remaining();
        let reply = answer.finish().map_err(str::to_owned)?;
        if !self.metadata().supports_tool_use && !reply.calls.is_empty() {
            return Err("Model returned tools despite disabled tool use".into());
        }
        if let Some(attempt) = attempt {
            attempt.finish(reply.context_tokens);
        }
        Ok(reply)
    }

    fn request_body(&self, messages: &[Message], tools: &[Tool]) -> Result<Value, &'static str> {
        let model = &self.route.model;
        let def = &self.connection().definition;
        let meta = self.metadata();
        if !meta.supports_vision && messages.iter().any(Message::has_image) {
            return Err("Selected model does not support images");
        }
        let max = meta.max_output_tokens;
        let choice = def.send_tool_choice;
        let mut body = match def.protocol {
            Protocol::Completion => {
                completion::encode(model, messages, tools, max, choice, def.stream_usage)
            }
            Protocol::Responses => responses::encode(model, messages, tools, max, choice)?,
            Protocol::Anthropic => anthropic::encode(model, messages, tools, max, choice)?,
            Protocol::Gemini => gemini::encode(model, messages, tools, max, choice)?,
        };
        if let Some(level) = &self.effort {
            let fields = meta
                .effort_fields(level)
                .ok_or("Unsupported thinking level")?;
            merge_fields(&mut body, fields);
        }
        Ok(body)
    }
}

// Only validated reasoning fields reach here. Preserve sibling keys such as
// Gemini's generationConfig.maxOutputTokens when applying a thinking budget.
fn merge_fields(body: &mut Value, fields: &Value) {
    if let (Some(target), Some(updates)) = (body.as_object_mut(), fields.as_object()) {
        for (key, value) in updates {
            merge_fields(target.entry(key).or_insert(Value::Null), value);
        }
    } else {
        body.clone_from(fields);
    }
}

async fn forward(answer: &mut Round, tx: Destination<'_>) -> Result<(), String> {
    let segments = answer.take_output();
    let Destination::Parent(tx) = tx else {
        if let Destination::Child(Some(run)) = tx {
            for segment in segments {
                match segment {
                    Segment::Thinking(text) => {
                        run.detail(crate::detail::Kind::Thinking, &text, None)
                    }
                    Segment::Text(text) => run.text(&text),
                }
            }
        }
        // Child and silent destinations never expose streamed text to viewers.
        return Ok(());
    };
    for segment in segments {
        let output = match segment {
            Segment::Thinking(text) => Output::Detail(crate::detail::Kind::Thinking, text, None),
            Segment::Text(text) => Output::Text(text),
        };
        tx.send(output).await.map_err(|_| "Session closed")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn compacted_history_starts_with_context_before_the_user_question() {
        let history = [
            Message::System("instructions".into()),
            Message::assistant(crate::compaction::summary_message("old conversation")),
            Message::user("new question"),
        ];
        let a = anthropic::encode("model", &history, &[], None, false).unwrap();
        let g = gemini::encode("model", &history, &[], None, false).unwrap();
        for (first, key) in [(&a["messages"][0], "content"), (&g["contents"][0], "parts")] {
            assert_eq!(first["role"], "user");
            assert!(
                first[key][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("old conversation")
            );
            assert_eq!(first[key][1]["text"], "new question");
        }
    }

    #[test]
    fn catalog_levels_determine_request_fields_without_accepting_raw_parameters() {
        use super::super::Provider;
        for (protocol, expected) in [
            ("openai-completion", json!({"reasoning_effort":"focused"})),
            (
                "openai-responses",
                json!({"reasoning":{"effort":"focused"}}),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let write = |name: &str, value: Value| {
                std::fs::write(dir.path().join(name), value.to_string()).unwrap()
            };
            write("settings.json", json!({"provider":"local","model":"demo"}));
            write(
                "models.json",
                json!({"providers":{"local":{
                    "protocol":protocol, "base_url":"https://example.org/v1", "fetch_models":true,
                    "model_metadata":{"demo":{"default_effort":"focused"}}
                }}}),
            );
            let registry = super::super::registry::Registry::configured(dir.path()).unwrap();
            write(
                "models-cache.json",
                json!({"local":{
                    "identity":registry.providers["local"].identity(), "models":["demo"],
                    "reasoning_levels":{"demo":["focused", {"model":"ignored"}, "quick"]}
                }}),
            );
            let provider = Provider::load(dir.path(), false).unwrap();
            assert_eq!(provider.models()[0].efforts, ["focused", "quick"]);
            let remote = provider.bound(provider.route()).unwrap();
            let body = remote.request_body(&[Message::user("test")], &[]).unwrap();
            assert_eq!(body["model"], "demo");
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(&body[key], value);
            }
        }
    }

    #[test]
    fn serialized_output_budget_spans_model_rounds() {
        let mut a = Round::new(Protocol::Completion, 2);
        a.append(br#"{"choices":[{"delta":{"content":"\n"}}]}"#, true)
            .unwrap();
        assert_eq!(a.take_output(), [Segment::Text("\n".into())]);
        assert_eq!(a.remaining(), 0);
        assert!(
            a.append(br#"{"choices":[{"delta":{"content":"x"}}]}"#, true)
                .is_err()
        );
    }
    #[tokio::test]
    async fn forwards_interleaved_thinking_and_text_in_frame_order() {
        let mut a = Round::new(Protocol::Completion, 64 * 1024);
        let mut decoder = Decoder::default();
        decoder
            .feed(
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"r1\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"t1\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"t2\",\"reasoning_content\":\"r2\"}}]}\n\n",
                )
                .as_bytes(),
                |data| a.append(data, true),
            )
            .unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        forward(&mut a, Destination::Parent(&tx)).await.unwrap();
        drop(tx);
        let mut outputs = Vec::new();
        while let Some(output) = rx.recv().await {
            outputs.push(match output {
                Output::Detail(crate::detail::Kind::Thinking, text, None) => {
                    format!("thinking:{text}")
                }
                Output::Text(text) => format!("text:{text}"),
                _ => panic!("unexpected output"),
            });
        }
        assert_eq!(
            outputs,
            vec![
                "thinking:r1".to_owned(),
                "text:t1".to_owned(),
                "thinking:r2".to_owned(),
                "text:t2".to_owned(),
            ]
        );
    }
    #[test]
    fn request_body_requests_stream_usage() {
        let mut body = completion::encode(
            "model",
            &[Message::user("hi")],
            &[Tool {
                name: "read".into(),
                description: "read".into(),
                parameters: json!({}),
            }],
            None,
            true,
            true,
        );
        merge_fields(&mut body, &json!({"reasoning_effort":"high"}));
        assert_eq!(body["model"], "model");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["tool_choice"], "auto");
        let plain = completion::encode("model", &[], &[], None, true, true);
        assert_eq!(plain["stream_options"]["include_usage"], true);
        assert!(plain.get("tools").is_none());
        assert!(plain.get("reasoning_effort").is_none());
    }
    #[test]
    fn streaming_keeps_reading_for_usage_after_finish() {
        let mut answer = Round::new(Protocol::Completion, 64 * 1024);
        let mut decoder = Decoder::default();
        decoder
            .feed(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                |data| answer.append(data, true),
            )
            .unwrap();
        assert!(answer.done() && !answer.ended());
        decoder
            .feed(
                b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
                |data| answer.append(data, true),
            )
            .unwrap();
        assert!(!answer.ended());
        decoder
            .feed(b"data: [DONE]\n\n", |data| answer.append(data, true))
            .unwrap();
        assert!(answer.ended());
        assert_eq!(answer.finish().unwrap().context_tokens, Some(5));
    }
}
