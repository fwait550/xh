//! Assemble an entire tool batch before admitting any call. Only visible text
//! is streamed to viewers. Reasoning is private to this turn's model requests.
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

const MAX_CALLS: usize = crate::store::roster::MAX_OPEN;
const MAX_ARGUMENTS: usize = 64 * 1024;
const MAX_REASONING: usize = 256 * 1024;
const INVALID: &str = "Invalid model tool call";

#[derive(Deserialize)]
struct Envelope {
    choices: Option<Vec<Choice>>,
    error: Option<serde::de::IgnoredAny>,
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
pub(super) struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

pub(super) struct Completion {
    pub assistant: Value,
    pub calls: Vec<Call>,
}

#[derive(Default)]
pub(super) struct Answer {
    text: String,
    reasoning: String,
    calls: Vec<Call>,
    refused: bool,
    done: bool,
    sent: usize,
    thinking_sent: usize,
    pub remaining: usize,
}

impl Answer {
    pub fn append(&mut self, data: &[u8], stream: bool) -> Result<(), &'static str> {
        if self.done || data.is_empty() {
            return Ok(());
        }
        if stream && data.trim_ascii() == b"[DONE]" {
            if !self.calls.is_empty() {
                return Err("Tool stream ended before finish_reason");
            }
            self.done = true;
            return Ok(());
        }
        let response: Envelope =
            serde_json::from_slice(data).map_err(|_| "Invalid model response")?;
        if response.error.is_some() {
            return Err("Model provider returned an error");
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
                if self.reasoning.len() + reasoning.len() > MAX_REASONING {
                    return Err("Model reasoning exceeded limit");
                }
                self.reasoning.push_str(&reasoning);
            }
            self.refused |= payload.refusal.as_ref().is_some_and(|r| !r.is_empty());
            for part in [payload.content, payload.refusal].into_iter().flatten() {
                let bytes = serde_json::to_vec(&part)
                    .map_err(|_| "Invalid model text")?
                    .len()
                    - 2;
                self.remaining = self
                    .remaining
                    .checked_sub(bytes)
                    .ok_or("Model response exceeded the 64 KiB output limit")?;
                self.text.push_str(&part);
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
                    if call.arguments.len() > MAX_ARGUMENTS || call.name.len() > 64 {
                        return Err(INVALID);
                    }
                }
            }
        } else if choice.finish_reason.is_none() {
            return Err("Missing model content");
        }
        match choice.finish_reason.as_deref() {
            Some("tool_calls") if !self.calls.is_empty() => self.done = true,
            Some("stop") if self.calls.is_empty() => self.done = true,
            Some("length") => return Err("Model reached its output limit"),
            Some("content_filter") => return Err("Model response was filtered"),
            Some(_) => return Err("Unsupported or incomplete model response"),
            None => self.done = !stream && self.calls.is_empty(),
        }
        Ok(())
    }
    pub fn done(&self) -> bool {
        self.done
    }
    pub fn take_thinking(&mut self) -> &str {
        let tail = &self.reasoning[self.thinking_sent..];
        self.thinking_sent = self.reasoning.len();
        tail
    }
    pub fn take_text(&mut self) -> &str {
        let tail = &self.text[self.sent..];
        self.sent = self.text.len();
        tail
    }
    pub fn finish(self) -> Result<Completion, &'static str> {
        if !self.done {
            return Err("Model stream ended without a completion marker");
        }
        if self.calls.is_empty() && self.text.is_empty() {
            return Err("Model returned no text");
        }
        if self.refused && !self.calls.is_empty() {
            return Err(INVALID);
        }
        let mut ids = HashSet::new();
        let mut calls = Vec::new();
        for c in &self.calls {
            if c.id.is_empty()
                || c.id.chars().any(char::is_control)
                || !ids.insert(&c.id)
                || c.name.is_empty()
                || !c
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                || !matches!(
                    serde_json::from_str::<Value>(&c.arguments),
                    Ok(Value::Object(_))
                )
            {
                return Err(INVALID);
            }
            calls.push(json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.arguments}}));
        }
        let mut assistant = json!({"role":"assistant","content":self.text});
        if !calls.is_empty() {
            assistant["tool_calls"] = Value::Array(calls);
            if !self.reasoning.is_empty() {
                assistant["reasoning_content"] = Value::String(self.reasoning);
            }
        }
        Ok(Completion {
            assistant,
            calls: self.calls,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn answer() -> Answer {
        Answer {
            remaining: 64 * 1024,
            ..Answer::default()
        }
    }
    #[test]
    fn fragmented_tools_and_reasoning_stay_out_of_visible_text() {
        let mut a = answer();
        for delta in [
            json!({"role":"assistant","content":null,"reasoning_content":"internal"}),
            json!({"tool_calls":[{"index":1,"id":"b","function":{"name":"list_files","arguments":"{}"}},{"index":0,"id":"a","function":{"name":"read_","arguments":"{\"path\":"}}]}),
            json!({"tool_calls":[{"index":0,"function":{"name":"file","arguments":"\"a\"}"}}]}),
        ] {
            a.append(
                json!({"choices":[{"delta":delta}]}).to_string().as_bytes(),
                true,
            )
            .unwrap();
            assert_eq!(a.take_text(), "");
        }
        a.append(
            br#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            true,
        )
        .unwrap();
        let r = a.finish().unwrap();
        assert_eq!(r.calls[0].name, "read_file");
        assert_eq!(r.calls[1].id, "b");
        assert_eq!(r.assistant["reasoning_content"], "internal");
    }
    #[test]
    fn reject_truncated_and_malformed_calls_before_execution() {
        for (i, arguments) in [(usize::MAX, "{}"), (1, "{}"), (0, "[]"), (0, "{")] {
            let mut a = answer();
            let chunk = json!({"choices":[{"delta":{"tool_calls":[{"index":i,"id":"a","function":{"name":"write_file","arguments":arguments}}]},"finish_reason":"tool_calls"}]});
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
}
