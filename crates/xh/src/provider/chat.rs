//! HTTP transport for one Chat Completions round. A turn may need many rounds.
use super::{
    Output, Remote,
    sse::Decoder,
    wire::{Answer, Completion},
};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Value, json};
use tokio::sync::mpsc;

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
        tx: Option<&mpsc::Sender<Output>>,
        budget: &mut usize,
    ) -> Result<Completion, String> {
        let mut body = json!({"model":self.route.model,"messages":messages,"stream":true});
        if let Some(effort) = self.effort.as_ref() {
            body["reasoning_effort"] = json!(effort);
        }
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            body["tool_choice"] = json!("auto");
        }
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
            while let Some(chunk) = response.chunk().await.map_err(network_error)? {
                let result = decoder.feed(&chunk, |data| answer.append(data, true));
                forward(&mut answer, tx).await?;
                result?;
                if answer.done() {
                    break;
                }
            }
        }
        *budget = answer.remaining;
        answer.finish().map_err(str::to_owned)
    }
}

async fn forward(answer: &mut Answer, tx: Option<&mpsc::Sender<Output>>) -> Result<(), String> {
    if let Some(tx) = tx {
        let thinking = answer.take_thinking();
        if !thinking.is_empty() {
            tx.send(Output::Detail(
                crate::detail::Kind::Thinking,
                thinking.to_owned(),
            ))
            .await
            .map_err(|_| "Session closed")?;
        }
    }
    let text = answer.take_text();
    if let Some(tx) = tx
        && !text.is_empty()
    {
        tx.send(Output::Text(text.to_owned()))
            .await
            .map_err(|_| "Session closed")?;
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
        assert_eq!(a.take_text(), "\n");
        assert_eq!(a.remaining, 0);
        assert!(
            a.append(br#"{"choices":[{"delta":{"content":"x"}}]}"#, true)
                .is_err()
        );
    }
}
