//! Text-only Chat Completions. Only validated text deltas enter the session.
use super::{Output, Remote, sse::Decoder};
use crate::protocol::{Status, Turn};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

// The private socket must still carry a 64-turn snapshot, even with JSON
// escaping. Count the serialized text bytes rather than assuming ASCII.
const MAX_OUTPUT: usize = 64 * 1024;
const MAX_CONTEXT: usize = 128 * 1024;
const MAX_JSON: usize = 1024 * 1024;

#[derive(Serialize)]
pub(super) struct Message {
    role: &'static str,
    content: String,
}

pub(super) fn messages(previous: &[Turn], current: &Turn) -> Vec<Message> {
    let mut budget = MAX_CONTEXT.saturating_sub(current.prompt.len());
    let mut messages = vec![Message {
        role: "user",
        content: current.prompt.clone(),
    }];
    for turn in previous
        .iter()
        .rev()
        .filter(|t| t.status == Status::Completed)
    {
        let Some(left) = budget.checked_sub(turn.prompt.len() + turn.output.len()) else {
            break;
        };
        budget = left;
        messages.push(Message {
            role: "assistant",
            content: turn.output.clone(),
        });
        messages.push(Message {
            role: "user",
            content: turn.prompt.clone(),
        });
    }
    messages.reverse();
    messages
}

#[derive(Deserialize)]
struct Completion {
    choices: Option<Vec<Choice>>,
    error: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    index: usize,
    delta: Option<Text>,
    message: Option<Text>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Text {
    content: Option<String>,
    refusal: Option<String>,
    tool_calls: Option<serde::de::IgnoredAny>,
    function_call: Option<serde::de::IgnoredAny>,
}

#[derive(Default)]
struct Answer {
    pending: String,
    written: usize,
    done: bool,
}

impl Answer {
    fn append(&mut self, data: &[u8], streaming: bool) -> Result<(), &'static str> {
        if self.done || data.is_empty() {
            return Ok(());
        }
        if streaming && data.trim_ascii() == b"[DONE]" {
            self.done = true;
            return Ok(());
        }
        let parsed: Completion =
            serde_json::from_slice(data).map_err(|_| "Invalid model response")?;
        if parsed.error.is_some() {
            return Err("Model provider returned an error");
        }
        let choices = parsed.choices.ok_or("Missing model choices")?;
        if choices.is_empty() && streaming {
            return Ok(());
        } // usage-only event
        let choice = choices
            .into_iter()
            .find(|c| c.index == 0)
            .ok_or("Missing first model choice")?;
        let text = if streaming {
            choice.delta
        } else {
            choice.message
        };
        if let Some(text) = text {
            if text.tool_calls.is_some() || text.function_call.is_some() {
                return Err("Model requested an unsupported tool call");
            }
            if let Some(part) = text.content.or(text.refusal) {
                let bytes = serde_json::to_vec(&part)
                    .map_err(|_| "Invalid model text")?
                    .len()
                    - 2;
                if self.written + bytes > MAX_OUTPUT {
                    return Err("Model response exceeded the 64 KiB output limit");
                }
                self.written += bytes;
                self.pending.push_str(&part);
            }
        } else if choice.finish_reason.is_none() {
            return Err("Missing model content");
        }
        match choice.finish_reason.as_deref() {
            Some("stop") => self.done = true,
            Some("length") => return Err("Model reached its output limit"),
            Some("content_filter") => return Err("Model response was filtered"),
            Some(_) => return Err("Model stopped with an unsupported finish reason"),
            None => self.done = !streaming,
        }
        Ok(())
    }

    async fn flush(&mut self, tx: &mpsc::Sender<Output>) -> Result<(), String> {
        if !self.pending.is_empty() {
            tx.send(Ok(Some(std::mem::take(&mut self.pending))))
                .await
                .map_err(|_| "Session closed")?;
        }
        Ok(())
    }
}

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
    pub(super) async fn complete(
        &self,
        messages: Vec<Message>,
        tx: &mpsc::Sender<Output>,
    ) -> Result<(), String> {
        #[derive(Serialize)]
        struct Request<'a> {
            model: &'a str,
            messages: Vec<Message>,
            stream: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            reasoning_effort: Option<&'a str>,
        }
        let mut request = self
            .client
            .post(&self.route.endpoint)
            .header(ACCEPT, "text/event-stream, application/json")
            .json(&Request {
                model: &self.route.model,
                messages,
                stream: true,
                reasoning_effort: self.effort.as_deref(),
            });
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
        if json {
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(network_error)? {
                if bytes.len() + chunk.len() > MAX_JSON {
                    return Err("Model JSON response too large".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            let result = answer.append(&bytes, false);
            answer.flush(tx).await?;
            result?;
        } else {
            let mut decoder = Decoder::default();
            while let Some(chunk) = response.chunk().await.map_err(network_error)? {
                let result = decoder.feed(&chunk, |data| answer.append(data, true));
                answer.flush(tx).await?;
                result?;
                if answer.done {
                    break;
                }
            }
        }
        if !answer.done {
            return Err("Model stream ended without a completion marker".into());
        }
        if answer.written == 0 {
            return Err("Model returned no text".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accept_text_after_a_null_role_and_reject_incomplete_or_unsupported_answers() {
        let mut a = Answer::default();
        a.append(
            br#"{"choices":[{"delta":{"role":"assistant","content":null}}]}"#,
            true,
        )
        .unwrap();
        assert_eq!(a.written, 0);
        a.append(br#"{"choices":[{"delta":{"content":"hi"}}]}"#, true)
            .unwrap();
        assert_eq!(a.pending, "hi");
        assert!(!a.done);
        for event in [
            r#"{"choices":[{"delta":{"tool_calls":[{}]}}]}"#,
            r#"{"choices":[{"finish_reason":"length"}]}"#,
            r#"{"error":{"message":"secret"}}"#,
            "invalid",
        ] {
            assert!(
                !a.append(event.as_bytes(), true)
                    .unwrap_err()
                    .contains("secret")
            );
        }
        a.append(b"[DONE]", true).unwrap();
        assert!(a.done);
    }
    #[test]
    fn cap_serialized_output_before_publication() {
        let mut a = Answer::default();
        let event =
            serde_json::json!({"choices":[{"delta":{"content":"\n".repeat(MAX_OUTPUT/2)}}]})
                .to_string();
        a.append(event.as_bytes(), true).unwrap();
        assert!(
            a.append(br#"{"choices":[{"delta":{"content":"x"}}]}"#, true)
                .is_err()
        );
        assert_eq!(a.pending.len(), MAX_OUTPUT / 2);
    }
}
