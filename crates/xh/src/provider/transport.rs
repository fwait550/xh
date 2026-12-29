//! One bounded HTTP exchange shared by the agent, workers and compactor.
use super::{
    Output, Remote, anthropic, completion, gemini, interactions,
    message::{Message, Tool},
    registry::{Definition, Protocol},
    responses,
    sse::Decoder,
    stream::{Completion, FinishError, Round, Segment},
};
use axum::body::Bytes;
use reqwest::{
    StatusCode,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::mpsc;

#[derive(Clone, Copy)]
pub(super) enum Destination<'a> {
    Parent(&'a mpsc::Sender<Output>),
    Child(Option<&'a crate::store::feed::Run>),
    Compact(&'a AtomicUsize),
    #[cfg(test)]
    Silent,
}

const MAX_JSON: usize = 10 * 1024 * 1024;

fn network_error(e: &reqwest::Error) -> String {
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
        self.request_once(messages, tools, tx, budget, meter, None)
            .await
    }

    pub(super) async fn request_once(
        &self,
        messages: &[Message],
        tools: &[Tool],
        tx: Destination<'_>,
        budget: &mut usize,
        meter: Option<&crate::metrics::Meter>,
        correction: Option<&mut bool>,
    ) -> Result<Completion, String> {
        let connection = self.connection();
        let protocol = connection.definition.protocol_for(&self.route.model);
        // Release the JSON tree before any await. All sends, including retries,
        // share the same immutable payload through cheap Bytes clones.
        let encoded = Bytes::from(
            serde_json::to_vec(&self.request_body(messages, tools)?)
                .map_err(|_| "Cannot encode model request")?,
        );
        let bytes = encoded.len();
        // One atomic admission for the whole turn, including concurrent workers.
        // Retries within a single logical request do not double-charge max_requests.
        let attempt = meter
            .map(|m| m.request(matches!(tx, Destination::Child(_)), bytes))
            .transpose()?;
        let mut retry_attempt = 0u32;
        loop {
            let mut auth_oauth_retry: Option<(String, String)> = None;
            let (endpoint_url, headers) = if let Some(auth_id) =
                connection.definition.auth_provider.as_deref()
            {
                let cred = match crate::auth::AuthManager::ensure_fresh_credential(
                    &self.profile,
                    &self.client,
                    auth_id,
                    None,
                )
                .await
                {
                    Ok(Some(cred)) => cred,
                    Ok(None) => {
                        if retry_attempt > 0 {
                            let _ = emit_retry(tx, None).await;
                        }
                        return Err(
                            "Missing provider credentials; sign in again with /login".into()
                        );
                    }
                    Err(err) => {
                        if crate::auth::flow::is_transient_refresh_error(&err) {
                            let reason = "Refreshing provider credentials after network error";
                            if let Some(delay) =
                                super::retry::compute_delay(&self.retry, retry_attempt + 1, None)
                            {
                                retry_attempt += 1;
                                emit_retry(
                                    tx,
                                    Some(crate::protocol::RetryState {
                                        attempt: retry_attempt,
                                        max_attempts: self.retry.max_retries,
                                        delay_ms: delay.as_millis() as u64,
                                        reason: reason.into(),
                                    }),
                                )
                                .await?;
                                tokio::time::sleep(delay).await;
                                continue;
                            }
                            if retry_attempt > 0 {
                                let _ = emit_retry(tx, None).await;
                            }
                            return Err(
                                "Could not refresh provider credentials due to a network error; try again"
                                    .into(),
                            );
                        }
                        if retry_attempt > 0 {
                            let _ = emit_retry(tx, None).await;
                        }
                        return Err(
                            "Missing or expired provider credentials; sign in again with /login"
                                .into(),
                        );
                    }
                };
                if let crate::auth::StoredCredential::Oauth {
                    access, refresh, ..
                } = &cred
                    && !refresh.is_empty()
                {
                    auth_oauth_retry = Some((auth_id.to_owned(), access.clone()));
                }
                build_auth_request_target(
                    auth_id,
                    &connection.definition,
                    &self.route.model,
                    &cred,
                    messages,
                )?
            } else {
                (
                    self.route.endpoint.clone(),
                    connection
                        .headers
                        .clone()
                        .ok_or("Missing provider credentials")?,
                )
            };
            let request = self
                .client
                .post(&endpoint_url)
                .headers(headers)
                .header(ACCEPT, "text/event-stream, application/json")
                .header(CONTENT_TYPE, "application/json")
                .body(encoded.clone());
            let mut response = match request.send().await {
                Ok(response) => response,
                Err(err) => {
                    let msg = network_error(&err);
                    if super::retry::classify_network_error(&err)
                        && let Some(delay) =
                            super::retry::compute_delay(&self.retry, retry_attempt + 1, None)
                    {
                        retry_attempt += 1;
                        emit_retry(
                            tx,
                            Some(crate::protocol::RetryState {
                                attempt: retry_attempt,
                                max_attempts: self.retry.max_retries,
                                delay_ms: delay.as_millis() as u64,
                                reason: msg,
                            }),
                        )
                        .await?;
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    if retry_attempt > 0 {
                        let _ = emit_retry(tx, None).await;
                    }
                    return Err(msg);
                }
            };
            if response.status() == StatusCode::UNAUTHORIZED
                && let Some((auth_id, failed_access)) = auth_oauth_retry
                && let Ok(Some(refreshed)) = crate::auth::AuthManager::ensure_fresh_credential(
                    &self.profile,
                    &self.client,
                    &auth_id,
                    Some(&failed_access),
                )
                .await
                && let Ok((retry_url, retry_headers)) = build_auth_request_target(
                    &auth_id,
                    &connection.definition,
                    &self.route.model,
                    &refreshed,
                    messages,
                )
            {
                response = match self
                    .client
                    .post(&retry_url)
                    .headers(retry_headers)
                    .header(ACCEPT, "text/event-stream, application/json")
                    .header(CONTENT_TYPE, "application/json")
                    .body(encoded.clone())
                    .send()
                    .await
                {
                    Ok(response) => response,
                    Err(err) => {
                        let msg = network_error(&err);
                        if super::retry::classify_network_error(&err)
                            && let Some(delay) =
                                super::retry::compute_delay(&self.retry, retry_attempt + 1, None)
                        {
                            retry_attempt += 1;
                            emit_retry(
                                tx,
                                Some(crate::protocol::RetryState {
                                    attempt: retry_attempt,
                                    max_attempts: self.retry.max_retries,
                                    delay_ms: delay.as_millis() as u64,
                                    reason: msg,
                                }),
                            )
                            .await?;
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                        if retry_attempt > 0 {
                            let _ = emit_retry(tx, None).await;
                        }
                        return Err(msg);
                    }
                };
            }
            let code = response.status();
            if !code.is_success() {
                let response_headers = response.headers().clone();
                // Inspect up to 64 KiB internally for retry classification only;
                // never surface the raw error body because it may contain secrets.
                let body_snippet = read_error_snippet(&mut response, 64 * 1024).await;
                if let super::retry::RetryDecision::Retry { server_delay } =
                    super::retry::classify_http_status(code, &response_headers, &body_snippet)
                    && let Some(delay) =
                        super::retry::compute_delay(&self.retry, retry_attempt + 1, server_delay)
                {
                    retry_attempt += 1;
                    emit_retry(
                        tx,
                        Some(crate::protocol::RetryState {
                            attempt: retry_attempt,
                            max_attempts: self.retry.max_retries,
                            delay_ms: delay.as_millis() as u64,
                            reason: super::retry::concise_http_reason(code),
                        }),
                    )
                    .await?;
                    tokio::time::sleep(delay).await;
                    continue;
                }
                if retry_attempt > 0 {
                    let _ = emit_retry(tx, None).await;
                }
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
            if retry_attempt > 0 {
                emit_retry(tx, None).await?;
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
            let mut answer =
                if protocol == Protocol::Anthropic && connection.definition.claude_code_oauth {
                    Round::new_with_tools(protocol, *budget, Some(tools))
                } else {
                    Round::new(protocol, *budget)
                };
            let mut emitted = false;
            let mut retry_reason: Option<String> = None;
            if json {
                let mut bytes = Vec::new();
                loop {
                    match response.chunk().await {
                        Ok(Some(chunk)) => {
                            if bytes.len() + chunk.len() > MAX_JSON {
                                return Err("Model JSON response too large".into());
                            }
                            bytes.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(err) => {
                            let msg = network_error(&err);
                            if super::retry::classify_network_error(&err) {
                                retry_reason = Some(msg);
                                break;
                            }
                            return Err(msg);
                        }
                    }
                }
                if retry_reason.is_none() {
                    let result = answer.append(&bytes, false);
                    emitted |= forward(&mut answer, tx).await?;
                    if let Err(err) = result {
                        if !emitted && super::retry::classify_stream_error(err) {
                            retry_reason = Some(err.to_owned());
                        } else {
                            return Err(err.to_owned());
                        }
                    }
                }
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
                        match response.chunk().await {
                            Ok(chunk) => chunk,
                            Err(err) => {
                                let msg = network_error(&err);
                                if !emitted && super::retry::classify_network_error(&err) {
                                    retry_reason = Some(msg);
                                    break;
                                }
                                return Err(msg);
                            }
                        }
                    };
                    let Some(chunk) = chunk else { break };
                    let result = decoder.feed(&chunk, |data| answer.append(data, true));
                    emitted |= forward(&mut answer, tx).await?;
                    if let Err(err) = result {
                        if !emitted && super::retry::classify_stream_error(err) {
                            retry_reason = Some(err.to_owned());
                            break;
                        }
                        return Err(err.to_owned());
                    }
                    if answer.ended() {
                        break;
                    }
                    if answer.done() && trailer_deadline.is_none() {
                        trailer_deadline =
                            Some(tokio::time::Instant::now() + std::time::Duration::from_secs(1));
                    }
                }
            }
            if let Some(reason) = retry_reason {
                if let Some(delay) =
                    super::retry::compute_delay(&self.retry, retry_attempt + 1, None)
                {
                    retry_attempt += 1;
                    emit_retry(
                        tx,
                        Some(crate::protocol::RetryState {
                            attempt: retry_attempt,
                            max_attempts: self.retry.max_retries,
                            delay_ms: delay.as_millis() as u64,
                            reason,
                        }),
                    )
                    .await?;
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(reason);
            }
            *budget = answer.remaining();
            let reply = match answer.checked_finish() {
                Ok(reply) => reply,
                Err(
                    err @ FinishError::Arguments {
                        text_free,
                        tokens,
                        input,
                        cached,
                        output,
                        reasoning,
                    },
                ) => {
                    // A rejected, completed batch is still billable. Never replay its calls.
                    if let Some(attempt) = attempt {
                        attempt.finish_phase(
                            crate::metrics::Phase::InvalidArguments,
                            tokens,
                            input,
                            cached,
                            output,
                            reasoning,
                        );
                    }
                    if text_free
                        && !tools.is_empty()
                        && self.metadata().supports_tool_use
                        && let Some(flag) = correction
                    {
                        *flag = true;
                    }
                    return Err(err.message().to_owned());
                }
                Err(err) => {
                    let msg = err.message().to_owned();
                    if !emitted
                        && super::retry::classify_stream_error(&msg)
                        && let Some(delay) =
                            super::retry::compute_delay(&self.retry, retry_attempt + 1, None)
                    {
                        retry_attempt += 1;
                        emit_retry(
                            tx,
                            Some(crate::protocol::RetryState {
                                attempt: retry_attempt,
                                max_attempts: self.retry.max_retries,
                                delay_ms: delay.as_millis() as u64,
                                reason: msg,
                            }),
                        )
                        .await?;
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(msg);
                }
            };
            if !self.metadata().supports_tool_use && !reply.calls.is_empty() {
                return Err("Model returned tools despite disabled tool use".into());
            }
            if let Some(attempt) = attempt {
                use crate::metrics::Phase;
                let phase = if matches!(tx, Destination::Compact(_)) {
                    Phase::Compact
                } else if reply.calls.is_empty() {
                    Phase::Answer
                } else if reply
                    .calls
                    .iter()
                    .any(|c| matches!(c.name.as_str(), "edit" | "write"))
                {
                    Phase::Edit
                } else {
                    Phase::Explore
                };
                attempt.finish_phase(
                    phase,
                    reply.context_tokens,
                    reply.input_tokens,
                    reply.cached_tokens,
                    reply.output_tokens,
                    reply.reasoning_tokens,
                );
            }
            return Ok(reply);
        }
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
        let protocol = def.protocol_for(model);
        let mut body = match protocol {
            Protocol::Completion => {
                completion::encode(model, messages, tools, max, choice, def.stream_usage)
            }
            Protocol::Responses => {
                if def.codex_mode {
                    responses::encode_with_options(model, messages, tools, max, choice, true)?
                } else {
                    responses::encode(model, messages, tools, max, choice)?
                }
            }
            Protocol::Anthropic => {
                if def.claude_code_oauth {
                    anthropic::encode_with_options(model, messages, tools, max, choice, true)?
                } else {
                    anthropic::encode(model, messages, tools, max, choice)?
                }
            }
            Protocol::Gemini => gemini::encode(model, messages, tools, max, choice)?,
            Protocol::GoogleInteractions => {
                interactions::encode(model, messages, tools, max, choice)?
            }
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

fn to_builtin_protocol(protocol: Protocol) -> crate::auth::BuiltinProtocol {
    match protocol {
        Protocol::Completion => crate::auth::BuiltinProtocol::OpenAiCompletion,
        Protocol::Responses => crate::auth::BuiltinProtocol::OpenAiResponses,
        Protocol::Anthropic => crate::auth::BuiltinProtocol::AnthropicMessages,
        Protocol::Gemini => crate::auth::BuiltinProtocol::GoogleGemini,
        Protocol::GoogleInteractions => crate::auth::BuiltinProtocol::GoogleInteractions,
    }
}

fn build_auth_request_target(
    auth_id: &str,
    def: &Definition,
    model: &str,
    cred: &crate::auth::StoredCredential,
    messages: &[Message],
) -> Result<(String, HeaderMap), String> {
    let builtin_protocol = to_builtin_protocol(def.protocol_for(model));
    let mut headers = crate::auth::build_request_headers_for_protocol(
        auth_id,
        cred,
        Some(model),
        Some(builtin_protocol),
    )
    .map_err(|_| "Invalid provider credentials")?;
    let mut url = def.endpoint(model);
    if auth_id == "azure" {
        let api_version = cred
            .env_value("AZURE_OPENAI_API_VERSION")
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("AZURE_OPENAI_API_VERSION")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "v1".to_owned());
        if api_version.len() > 64
            || !api_version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err("Invalid AZURE_OPENAI_API_VERSION".into());
        }
        let sep = if url.contains('?') { '&' } else { '?' };
        url = format!("{url}{sep}api-version={api_version}");
    }
    if auth_id == "github-copilot" {
        let initiator = if messages
            .last()
            .is_some_and(|m| matches!(m, Message::Assistant { .. } | Message::Tool { .. }))
        {
            "agent"
        } else {
            "user"
        };
        headers.insert(
            HeaderName::from_static("x-initiator"),
            HeaderValue::from_static(initiator),
        );
        headers.insert(
            HeaderName::from_static("openai-intent"),
            HeaderValue::from_static("conversation-edits"),
        );
        if messages.iter().any(Message::has_image) {
            headers.insert(
                HeaderName::from_static("copilot-vision-request"),
                HeaderValue::from_static("true"),
            );
        }
        let test_oauth_active = crate::auth::pkce::test_oauth_base_url()
            .ok()
            .flatten()
            .is_some();
        if !test_oauth_active
            && !super::is_loopback_http(&def.base_url)
            && let crate::auth::StoredCredential::Oauth {
                access,
                enterprise_domain,
                base_url,
                ..
            } = cred
        {
            let dynamic_base = base_url.clone().unwrap_or_else(|| {
                crate::auth::catalog::copilot_base_url_from_token(
                    access,
                    enterprise_domain.as_deref(),
                )
            });
            if let Ok(validated) = super::registry::base_url(&dynamic_base) {
                url = def.endpoint_with_base(&validated, model);
            }
        }
    }
    Ok((url, headers))
}

// Objects merge recursively keeping unspecified siblings; arrays, null and
// scalars replace the key. Protected paths are rejected before requests.
fn merge_fields(body: &mut Value, fields: &Value) {
    if let (Some(target), Some(updates)) = (body.as_object_mut(), fields.as_object()) {
        for (key, value) in updates {
            merge_fields(target.entry(key).or_insert(Value::Null), value);
        }
    } else {
        body.clone_from(fields);
    }
}

async fn emit_retry(
    tx: Destination<'_>,
    state: Option<crate::protocol::RetryState>,
) -> Result<(), String> {
    if let Destination::Parent(tx) = tx {
        tx.send(Output::Retry(state))
            .await
            .map_err(|_| "Session closed")?;
    }
    Ok(())
}

async fn read_error_snippet(response: &mut reqwest::Response, limit: usize) -> String {
    let mut buf = Vec::new();
    while buf.len() < limit {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let take = chunk.len().min(limit - buf.len());
                buf.extend_from_slice(&chunk[..take]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

async fn forward(answer: &mut Round, tx: Destination<'_>) -> Result<bool, String> {
    let segments = answer.take_output();
    if segments.is_empty() {
        return Ok(false);
    }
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
            return Ok(true);
        }
        if let Destination::Compact(received) = tx {
            // Retried streams can replay a prefix. Only expose the largest
            // summary length seen, keeping silent requests eligible for retry.
            received.fetch_max(answer.summary_bytes(), Ordering::Relaxed);
        }
        return Ok(false);
    };
    for segment in segments {
        let output = match segment {
            Segment::Thinking(text) => Output::Detail(crate::detail::Kind::Thinking, text, None),
            Segment::Text(text) => Output::Text(text),
        };
        tx.send(output).await.map_err(|_| "Session closed")?;
    }
    Ok(true)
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
    async fn compact_counts_only_summary_bytes_and_ignores_replayed_prefixes() {
        let received = AtomicUsize::new(0);
        let destination = Destination::Compact(&received);
        let mut round = Round::new(Protocol::Completion, 1024);
        for (delta, bytes) in [
            (json!({"reasoning_content":"private thinking"}), 0),
            (json!({"content":" \n"}), 0),
            (json!({"content":"你好"}), 6),
            (json!({"content":"  "}), 6),
            (json!({"content":"a"}), 9),
        ] {
            let frame = json!({"choices":[{"delta":delta}]}).to_string();
            round.append(frame.as_bytes(), true).unwrap();
            assert!(!forward(&mut round, destination).await.unwrap());
            assert_eq!(received.load(Ordering::Relaxed), bytes);
        }
        let mut retry = Round::new(Protocol::Completion, 1024);
        retry
            .append(br#"{"choices":[{"delta":{"content":"abc"}}]}"#, true)
            .unwrap();
        assert!(!forward(&mut retry, destination).await.unwrap());
        assert_eq!(received.load(Ordering::Relaxed), 9);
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
    fn merge_fields_recurses_and_replaces_other_values() {
        let mut body = json!({
            "obj": {"keep": 1, "nest": {"a": 1}},
            "arr": [1], "scalar": "base", "gone": {"x": 1},
        });
        merge_fields(
            &mut body,
            &json!({
                "obj": {"nest": {"b": 2}, "extra": null},
                "arr": [2, 3], "scalar": "next", "gone": null, "new": false,
            }),
        );
        assert_eq!(
            body,
            json!({
                "obj": {"keep": 1, "nest": {"a": 1, "b": 2}, "extra": null},
                "arr": [2, 3], "scalar": "next", "gone": null, "new": false,
            })
        );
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

    #[test]
    fn google_interactions_and_copilot_multi_protocol_build_expected_requests() {
        use super::super::Provider;
        let dir = tempfile::tempdir().unwrap();
        let oauth = crate::auth::StoredCredential::Oauth {
            access: "tid=1;proxy-ep=proxy.business.githubcopilot.com".into(),
            refresh: "gho-ref".into(),
            expires: i64::MAX / 2,
            account_id: None,
            email: None,
            client_id: None,
            enterprise_domain: None,
            issuer: None,
            base_url: None,
            dpop_key: None,
            dpop_nonce: None,
            available_models: vec![],
        };
        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.insert("google".into(), oauth.clone());
            map.insert("github-copilot".into(), oauth.clone());
            Ok(())
        })
        .unwrap();

        // Google Interactions request body merges thinking_level + max_output_tokens.
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"google","model":"gemini-4-neon","effort":"high"}"#,
        )
        .unwrap();
        let provider = Provider::load(dir.path(), false).unwrap();
        let remote = provider.bound(provider.route()).unwrap();
        let body = remote.request_body(&[Message::user("hello")], &[]).unwrap();
        assert_eq!(body["model"], "gemini-4-neon");
        assert_eq!(body["stream"], true);
        assert_eq!(body["generation_config"]["thinking_level"], "high");
        assert_eq!(body["generation_config"]["thinking_summaries"], "auto");
        assert_eq!(body["generation_config"]["max_output_tokens"], 65_536);

        // GitHub Copilot multi-protocol routing + headers.
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"github-copilot","model":"claude-sonnet-5.5"}"#,
        )
        .unwrap();
        let provider = Provider::load(dir.path(), false).unwrap();
        let remote = provider.bound(provider.route()).unwrap();
        let def = &remote.connection().definition;

        let user_msg = [Message::User(vec![
            super::super::message::Part::Text("look".into()),
            super::super::message::Part::Image {
                mime: "image/png".into(),
                data: "AAAA".into(),
            },
        ])];
        let (url, headers) = build_auth_request_target(
            "github-copilot",
            def,
            "claude-sonnet-5.5",
            &oauth,
            &user_msg,
        )
        .unwrap();
        assert_eq!(url, "https://api.business.githubcopilot.com/v1/messages");
        assert_eq!(headers["x-initiator"], "user");
        assert_eq!(headers["openai-intent"], "conversation-edits");
        assert_eq!(headers["copilot-vision-request"], "true");
        assert_eq!(headers["anthropic-version"], "2023-06-01");

        let agent_msg = [
            Message::user("hi"),
            Message::Tool {
                id: "call_1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
            },
        ];
        let (url, headers) =
            build_auth_request_target("github-copilot", def, "gpt-6.2-astra", &oauth, &agent_msg)
                .unwrap();
        assert_eq!(url, "https://api.business.githubcopilot.com/responses");
        assert_eq!(headers["x-initiator"], "agent");
        assert!(headers.get("copilot-vision-request").is_none());
        assert!(headers.get("anthropic-version").is_none());

        let (url, _) =
            build_auth_request_target("github-copilot", def, "gemini-4-neon", &oauth, &agent_msg)
                .unwrap();
        assert_eq!(
            url,
            "https://api.business.githubcopilot.com/chat/completions"
        );
    }

    #[tokio::test]
    async fn oauth_401_retries_once_with_refreshed_token_and_preserves_meter_budget() {
        use axum::{Router, extract::State, http::HeaderMap as AxumHeaders, routing::post};
        use std::sync::{Arc, Mutex};

        type RetryState = (std::path::PathBuf, Arc<Mutex<Vec<Bytes>>>);
        let dir = tempfile::tempdir().unwrap();
        let profile_dir = dir.path().to_path_buf();
        let make_oauth = |access: &str| crate::auth::StoredCredential::Oauth {
            access: access.into(),
            refresh: "ref-token".into(),
            expires: i64::MAX / 2,
            account_id: Some("acct-1".into()),
            email: None,
            client_id: None,
            enterprise_domain: None,
            issuer: None,
            base_url: None,
            dpop_key: None,
            dpop_nonce: None,
            available_models: vec![],
        };
        crate::auth::AuthStore::mutate(&profile_dir, |map| {
            map.insert("openai-codex".into(), make_oauth("stale-token"));
            Ok(())
        })
        .unwrap();

        let payloads = Arc::new(Mutex::new(Vec::new()));
        let state = (profile_dir.clone(), payloads.clone());
        let app = Router::new()
            .route(
                "/responses",
                post(
                    |State((dir, payloads)): State<RetryState>,
                     headers: AxumHeaders,
                     body: Bytes| async move {
                        let first = {
                            let mut bodies = payloads.lock().unwrap();
                            bodies.push(body);
                            bodies.len() == 1
                        };
                        let auth = headers
                            .get(reqwest::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if first {
                            assert_eq!(auth, "Bearer stale-token");
                            // Simulate rotated token persisted in auth.json so ensure_fresh_credential returns fresh-token.
                            crate::auth::AuthStore::mutate(&dir, |map| {
                                map.insert(
                                    "openai-codex".into(),
                                    crate::auth::StoredCredential::Oauth {
                                        access: "fresh-token".into(),
                                        refresh: "ref-token-2".into(),
                                        expires: i64::MAX / 2,
                                        account_id: Some("acct-1".into()),
                                        email: None,
                                        client_id: None,
                                        enterprise_domain: None,
                                        issuer: None,
                                        base_url: None,
                                        dpop_key: None,
                                        dpop_nonce: None,
                                        available_models: vec![],
                                    },
                                );
                                Ok(())
                            })
                            .unwrap();
                            return (
                                StatusCode::UNAUTHORIZED,
                                [(CONTENT_TYPE, "application/json")],
                                r#"{"error":"expired"}"#.to_owned(),
                            );
                        }
                        assert_eq!(auth, "Bearer fresh-token");
                        (
                            StatusCode::OK,
                            [(CONTENT_TYPE, "application/json")],
                            json!({
                                "status": "completed",
                                "output": [{
                                    "type": "message",
                                    "role": "assistant",
                                    "content": [{"type": "output_text", "text": "retried ok"}]
                                }]
                            })
                            .to_string(),
                        )
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // models.json entry for openai-codex with no api_key_env uses auth.json credentials dynamically.
        std::fs::write(
            profile_dir.join("models.json"),
            json!({
                "providers": {
                    "openai-codex": {
                        "protocol": "openai-responses",
                        "base_url": format!("http://{addr}"),
                        "model_metadata": {"gpt-6.3-astra": {}}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            profile_dir.join("settings.json"),
            json!({"provider": "openai-codex", "model": "gpt-6.3-astra"}).to_string(),
        )
        .unwrap();

        let provider = super::super::Provider::load(&profile_dir, false).unwrap();
        let remote = provider.bound(provider.route()).unwrap();
        let meter = crate::metrics::Meter::new(Some(1));
        let mut budget = 64 * 1024;
        let completion = remote
            .request(
                &[Message::user("hi")],
                &[],
                Destination::Silent,
                &mut budget,
                Some(&meter),
            )
            .await
            .unwrap();
        assert_eq!(completion.assistant.text(), "retried ok");
        let payloads = payloads.lock().unwrap();
        assert_eq!(payloads.len(), 2);
        assert!(!payloads[0].is_empty());
        assert_eq!(payloads[0], payloads[1]);
        let stats = meter.final_stats();
        assert_eq!(stats.requests, 1);
        assert_eq!(stats.request_bytes, payloads[0].len() as u64);

        server.abort();
    }

    #[test]
    fn multi_protocol_base_url_override_and_azure_api_version_build_expected_targets() {
        use super::super::Provider;
        use std::collections::BTreeMap;

        let dir = tempfile::tempdir().unwrap();
        let azure_cred = crate::auth::StoredCredential::ApiKey {
            key: "az-secret".into(),
            env: BTreeMap::from([
                (
                    "AZURE_OPENAI_BASE_URL".into(),
                    "https://demo-res.openai.azure.com/openai/v1".into(),
                ),
                (
                    "AZURE_OPENAI_API_VERSION".into(),
                    "2025-04-01-preview".into(),
                ),
            ]),
        };
        let opencode_cred = crate::auth::StoredCredential::ApiKey {
            key: "oc-secret".into(),
            env: BTreeMap::new(),
        };
        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.insert("azure".into(), azure_cred.clone());
            map.insert("opencode".into(), opencode_cred.clone());
            Ok(())
        })
        .unwrap();

        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"azure","model":"gpt-6.2-sol"}"#,
        )
        .unwrap();
        let provider = Provider::load(dir.path(), false).unwrap();
        let remote = provider.bound(provider.route()).unwrap();
        let def = &remote.connection().definition;
        let (url, headers) =
            build_auth_request_target("azure", def, "gpt-6.2-sol", &azure_cred, &[]).unwrap();
        assert_eq!(
            url,
            "https://demo-res.openai.azure.com/openai/v1/responses?api-version=2025-04-01-preview"
        );
        assert_eq!(headers["api-key"], "az-secret");
        assert!(headers.get(reqwest::header::AUTHORIZATION).is_none());

        let (url, _) =
            build_auth_request_target("azure", def, "deepseek-v4-pro", &azure_cred, &[]).unwrap();
        assert_eq!(
            url,
            "https://demo-res.openai.azure.com/openai/v1/chat/completions?api-version=2025-04-01-preview"
        );

        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"opencode","model":"claude-sonnet-5-5"}"#,
        )
        .unwrap();
        let provider = Provider::load(dir.path(), false).unwrap();
        let remote = provider.bound(provider.route()).unwrap();
        let def = &remote.connection().definition;
        let (url, headers) =
            build_auth_request_target("opencode", def, "claude-sonnet-5-5", &opencode_cred, &[])
                .unwrap();
        assert_eq!(url, "https://opencode.ai/inference/anthropic/v1/messages");
        assert_eq!(headers["x-api-key"], "oc-secret");
        assert_eq!(headers["anthropic-version"], "2023-06-01");

        let (url, headers) =
            build_auth_request_target("opencode", def, "gemini-4-neon", &opencode_cred, &[])
                .unwrap();
        assert_eq!(
            url,
            "https://opencode.ai/inference/google/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse"
        );
        assert_eq!(headers["x-goog-api-key"], "oc-secret");

        let (url, headers) =
            build_auth_request_target("opencode", def, "kimi-k3.1-pro", &opencode_cred, &[])
                .unwrap();
        assert_eq!(
            url,
            "https://opencode.ai/inference/openai/v1/chat/completions"
        );
        assert_eq!(headers[reqwest::header::AUTHORIZATION], "Bearer oc-secret");
    }
}
