//! HTTP transport for one Chat Completions round. A turn may need many rounds.
use super::{
    Output, Remote,
    sse::Decoder,
    wire::{Answer, Completion, Segment},
};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Value, json};
use tokio::sync::mpsc;

#[derive(Clone, Copy)]
pub(super) enum Destination<'a> {
    Parent(&'a mpsc::Sender<Output>),
    Child(Option<&'a crate::store::feed::Run>),
    Silent,
}

const MAX_JSON: usize = 1024 * 1024;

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
        messages: &[Value],
        tools: &[Value],
        tx: Destination<'_>,
        budget: &mut usize,
    ) -> Result<Completion, String> {
        let body = request_body(&self.route.model, messages, tools, self.effort.as_deref());
        let encoded = serde_json::to_vec(&body).map_err(|_| "Cannot encode model request")?;
        if encoded.len() > 2 * 1024 * 1024 {
            return Err("Tool conversation reached the request size limit".into());
        }
        let mut request = self
            .client
            .post(&self.route.endpoint)
            .header(ACCEPT, "text/event-stream, application/json")
            .header(CONTENT_TYPE, "application/json")
            .body(encoded);
        if let Some(key) = &self.auth {
            request = request.header(AUTHORIZATION, key.clone());
        }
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
        let mut answer = Answer::default();
        answer.remaining = *budget;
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
        *budget = answer.remaining;
        answer.finish().map_err(str::to_owned)
    }
}

fn request_body(model: &str, messages: &[Value], tools: &[Value], effort: Option<&str>) -> Value {
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if let Some(effort) = effort {
        body["reasoning_effort"] = json!(effort);
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
        body["tool_choice"] = json!("auto");
    }
    body
}

async fn forward(answer: &mut Answer, tx: Destination<'_>) -> Result<(), String> {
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
    #[test]
    fn serialized_output_budget_spans_model_rounds() {
        let mut a = Answer::default();
        a.remaining = 2;
        a.append(br#"{"choices":[{"delta":{"content":"\n"}}]}"#, true)
            .unwrap();
        assert_eq!(a.take_output(), [Segment::Text("\n".into())]);
        assert_eq!(a.remaining, 0);
        assert!(
            a.append(br#"{"choices":[{"delta":{"content":"x"}}]}"#, true)
                .is_err()
        );
    }
    #[tokio::test]
    async fn forwards_interleaved_thinking_and_text_in_frame_order() {
        let mut a = Answer::default();
        a.remaining = 64 * 1024;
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
        let body = request_body(
            "model",
            &[json!({"role": "user", "content": "hi"})],
            &[json!({"type": "function", "function": {"name": "read"}})],
            Some("high"),
        );
        assert_eq!(body["model"], "model");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["tool_choice"], "auto");
        let plain = request_body("model", &[], &[], None);
        assert_eq!(plain["stream_options"]["include_usage"], true);
        assert!(plain.get("tools").is_none());
        assert!(plain.get("reasoning_effort").is_none());
    }
    #[test]
    fn streaming_keeps_reading_for_usage_after_finish() {
        let mut answer = Answer::default();
        answer.remaining = 64 * 1024;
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
