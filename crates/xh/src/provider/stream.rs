//! Shared stream accounting and tool admission for all model protocols.
use super::{
    anthropic, completion, gemini, interactions,
    message::{Call, Message, Tool},
    registry::Protocol,
    responses,
};
use serde_json::Value;
use std::collections::HashSet;

pub(super) const MAX_CALLS: usize = crate::store::roster::MAX_OPEN;
pub(super) const MAX_ARGUMENTS: usize = 64 * 1024;
pub(super) const MAX_WRITE_ARGUMENTS: usize = 2 * 1024 * 1024;
const MAX_BATCH_ARGUMENTS: usize = 4 * 1024 * 1024;
const MAX_REPLAY: usize = 10 * 1024 * 1024;
const MAX_REASONING: usize = 256 * 1024;
pub(super) const INVALID_CALL: &str = "Invalid model tool call";

// Only a complete, text-free batch with malformed arguments can be regenerated.
// All other errors, including invalid IDs and incomplete streams, remain fatal.
pub(super) enum FinishError {
    Arguments {
        text_free: bool,
        tokens: Option<u64>,
        input: Option<u64>,
        cached: Option<u64>,
        output: Option<u64>,
        reasoning: Option<u64>,
    },
    Fatal(&'static str),
}

impl FinishError {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Arguments { .. } => INVALID_CALL,
            Self::Fatal(message) => message,
        }
    }
}
pub(super) const CALL_TOO_LARGE: &str =
    "Model tool call arguments exceeded the limit; split the work into smaller calls";
pub(super) const BATCH_TOO_LARGE: &str =
    "Model tool call batch exceeded the 4 MiB limit; split the work into smaller batches";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Segment {
    Thinking(String),
    Text(String),
}

pub(super) struct Completion {
    pub assistant: Message,
    pub calls: Vec<Call>,
    pub context_tokens: Option<u64>,
    pub input_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}

pub(super) struct Output {
    pub text: String,
    pub calls: Vec<Call>,
    pub context_tokens: Option<u64>,
    pub input_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub replay: Option<Value>,
    segments: Vec<Segment>,
    done: bool,
    reasoning_bytes: usize,
    argument_bytes: usize,
    remaining: usize,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            text: String::new(),
            calls: Vec::new(),
            context_tokens: None,
            input_tokens: None,
            cached_tokens: None,
            output_tokens: None,
            reasoning_tokens: None,
            replay: None,
            segments: Vec::new(),
            done: false,
            reasoning_bytes: 0,
            argument_bytes: 0,
            remaining: 64 * 1024,
        }
    }
}

impl Output {
    pub fn text(&mut self, text: &str) -> Result<(), &'static str> {
        if text.is_empty() {
            return Ok(());
        }
        // The session's persisted text budget counts JSON escaping, excluding quotes.
        let bytes = serde_json::to_vec(text)
            .map_err(|_| "Invalid model text")?
            .len()
            - 2;
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or("Model output limit reached")?;
        self.text.push_str(text);
        if let Some(Segment::Text(last)) = self.segments.last_mut() {
            last.push_str(text);
        } else {
            self.segments.push(Segment::Text(text.into()));
        }
        Ok(())
    }

    pub fn thinking(&mut self, text: &str) -> Result<(), &'static str> {
        if text.is_empty() {
            return Ok(());
        }
        self.reasoning_bytes += text.len();
        if self.reasoning_bytes > MAX_REASONING {
            return Err("Model reasoning exceeded limit");
        }
        if let Some(Segment::Thinking(last)) = self.segments.last_mut() {
            last.push_str(text);
        } else {
            self.segments.push(Segment::Thinking(text.into()));
        }
        Ok(())
    }

    #[cfg(test)]
    fn call(&mut self, call: Call) -> Result<(), &'static str> {
        self.admit([call])
    }

    // Admit a complete tool batch atomically so no partial batch is exposed.
    pub fn admit(&mut self, calls: impl IntoIterator<Item = Call>) -> Result<(), &'static str> {
        let mut admitted = Vec::new();
        let mut total = self.argument_bytes;
        for call in calls {
            if self.calls.len().saturating_add(admitted.len()) >= MAX_CALLS {
                return Err(INVALID_CALL);
            }
            let limit = if call.name == "write" {
                MAX_WRITE_ARGUMENTS
            } else {
                MAX_ARGUMENTS
            };
            if call.arguments.len() > limit {
                return Err(CALL_TOO_LARGE);
            }
            total = total
                .checked_add(call.arguments.len())
                .ok_or(BATCH_TOO_LARGE)?;
            if total > MAX_BATCH_ARGUMENTS {
                return Err(BATCH_TOO_LARGE);
            }
            admitted.push(call);
        }
        self.argument_bytes = total;
        self.calls.extend(admitted);
        Ok(())
    }

    pub fn usage(&mut self, input: Option<u64>, output: Option<u64>, total: Option<u64>) {
        if let Some(n) = input.filter(|&n| n <= i64::MAX as u64) {
            self.input_tokens = Some(n);
        }
        if let Some(n) = output.filter(|&n| n <= i64::MAX as u64) {
            self.output_tokens = Some(n);
        }
        if let Some(tokens) = total
            .or_else(|| input?.checked_add(output?))
            .filter(|&n| n <= i64::MAX as u64)
        {
            self.context_tokens = Some(tokens);
        }
    }

    // Streaming providers may report the breakdown before or after the total.
    // Validate the two counters together once the response is complete.
    pub fn reasoning_usage(&mut self, reasoning: Option<u64>) {
        if let Some(n) = reasoning.filter(|&n| n <= i64::MAX as u64) {
            self.reasoning_tokens = Some(n);
        }
    }

    pub fn cache_usage(&mut self, input: Option<u64>, cached: Option<u64>) {
        let Some(input) = input.filter(|&n| n <= i64::MAX as u64) else {
            return;
        };
        self.input_tokens = Some(input);
        self.cached_tokens = cached.filter(|&n| n <= i64::MAX as u64 && n <= input);
    }

    pub fn replay(&mut self, value: Value) -> Result<(), &'static str> {
        if serde_json::to_vec(&value)
            .map_err(|_| "Invalid model replay")?
            .len()
            > MAX_REPLAY
        {
            return Err("Model replay exceeded limit");
        }
        self.replay = Some(value);
        Ok(())
    }

    pub fn done(&mut self) {
        self.done = true;
    }
    pub fn is_done(&self) -> bool {
        self.done
    }
}

enum Decoder {
    Completion(completion::Decoder),
    Responses(responses::Decoder),
    Anthropic(anthropic::Decoder),
    Gemini(gemini::Decoder),
    Interactions(interactions::Decoder),
}

pub(super) struct Round {
    decoder: Decoder,
    out: Output,
    bytes: usize,
}

impl Round {
    pub fn new(protocol: Protocol, budget: usize) -> Self {
        Self::new_with_tools(protocol, budget, None)
    }

    pub fn new_with_tools(
        protocol: Protocol,
        budget: usize,
        claude_code_tools: Option<&[Tool]>,
    ) -> Self {
        let decoder = match protocol {
            Protocol::Completion => Decoder::Completion(Default::default()),
            Protocol::Responses => Decoder::Responses(Default::default()),
            Protocol::Anthropic => match claude_code_tools {
                Some(tools) => Decoder::Anthropic(anthropic::Decoder::with_declared_tools(tools)),
                None => Decoder::Anthropic(Default::default()),
            },
            Protocol::Gemini => Decoder::Gemini(Default::default()),
            Protocol::GoogleInteractions => Decoder::Interactions(Default::default()),
        };
        Self {
            decoder,
            out: Output {
                remaining: budget,
                ..Default::default()
            },
            bytes: 0,
        }
    }

    pub fn append(&mut self, data: &[u8], stream: bool) -> Result<(), &'static str> {
        if self.ended() || data.trim_ascii().is_empty() {
            return Ok(());
        }
        self.bytes += data.len();
        if self.bytes > 16 * 1024 * 1024 {
            return Err("Model stream exceeded limit");
        }
        // openai-completion also has a non-JSON terminator and usage trailers.
        if let Decoder::Completion(decoder) = &mut self.decoder {
            return decoder.append(data, stream, &mut self.out);
        }
        let value: Value = serde_json::from_slice(data).map_err(|_| "Invalid model response")?;
        if value.get("error").is_some_and(|v| !v.is_null()) {
            return Err("Model provider returned an error");
        }
        match &mut self.decoder {
            Decoder::Responses(decoder) => decoder.append(&value, stream, &mut self.out),
            Decoder::Anthropic(decoder) => decoder.append(&value, stream, &mut self.out),
            Decoder::Gemini(decoder) => decoder.append(&value, stream, &mut self.out),
            Decoder::Interactions(decoder) => decoder.append(&value, stream, &mut self.out),
            Decoder::Completion(_) => unreachable!(),
        }
    }

    pub fn take_output(&mut self) -> Vec<Segment> {
        std::mem::take(&mut self.out.segments)
    }
    pub fn summary_bytes(&self) -> usize {
        self.out.text.trim().len()
    }
    pub fn remaining(&self) -> usize {
        self.out.remaining
    }
    pub fn ended(&self) -> bool {
        match &self.decoder {
            Decoder::Completion(decoder) => decoder.ended,
            _ => self.done(),
        }
    }
    pub fn done(&self) -> bool {
        self.out.is_done()
    }

    // No call reaches the executor until a terminal event and the entire batch are valid.
    #[cfg(test)]
    pub fn finish(self) -> Result<Completion, &'static str> {
        self.checked_finish().map_err(|e| e.message())
    }

    pub fn checked_finish(self) -> Result<Completion, FinishError> {
        if !self.done() {
            return Err(FinishError::Fatal(
                "Model stream ended without a completion marker",
            ));
        }
        let Output {
            text,
            calls,
            context_tokens,
            input_tokens,
            cached_tokens,
            output_tokens,
            reasoning_tokens,
            replay,
            ..
        } = self.out;
        if calls.is_empty() && text.is_empty() {
            return Err(FinishError::Fatal("Model returned no text"));
        }
        let mut ids = HashSet::new();
        for call in &calls {
            if call.id.is_empty()
                || call.id.len() > 512
                || call.id.chars().any(char::is_control)
                || !ids.insert(&call.id)
                || call.name.is_empty()
                || call.name.len() > 64
                || !call
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err(FinishError::Fatal(INVALID_CALL));
            }
        }
        if calls.iter().any(|call| {
            !matches!(
                serde_json::from_str::<Value>(&call.arguments),
                Ok(Value::Object(_))
            )
        }) {
            return Err(FinishError::Arguments {
                text_free: text.is_empty(),
                tokens: context_tokens,
                input: input_tokens,
                cached: cached_tokens,
                output: output_tokens,
                reasoning: reasoning_tokens,
            });
        }
        Ok(Completion {
            assistant: Message::Assistant {
                text,
                calls: calls.clone(),
                replay,
            },
            calls,
            context_tokens,
            input_tokens,
            cached_tokens,
            output_tokens,
            reasoning_tokens: reasoning_tokens.filter(|n| output_tokens.is_some_and(|o| *n <= o)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_call_id_rejects_the_whole_batch_for_each_protocol() {
        let payloads = [
            (
                Protocol::Completion,
                json!({"choices":[{"message":{"tool_calls":[
                {"id":"same","function":{"name":"read","arguments":"{}"}},
                {"id":"same","function":{"name":"edit","arguments":"{}"}}
            ]},"finish_reason":"tool_calls"}]}),
            ),
            (
                Protocol::Responses,
                json!({"status":"completed","output":[
                    {"type":"function_call","call_id":"same","name":"read","arguments":"{}"},
                    {"type":"function_call","call_id":"same","name":"edit","arguments":"{}"}
                ]}),
            ),
            (
                Protocol::Anthropic,
                json!({"type":"message","role":"assistant","stop_reason":"tool_use","content":[
                    {"type":"tool_use","id":"same","name":"read","input":{}},
                    {"type":"tool_use","id":"same","name":"edit","input":{}}
                ]}),
            ),
            (
                Protocol::Gemini,
                json!({"candidates":[{"finishReason":"STOP","content":{"role":"model","parts":[
                    {"functionCall":{"id":"same","name":"read","args":{}}},
                    {"functionCall":{"id":"same","name":"edit","args":{}}}
                ]}}]}),
            ),
            (
                Protocol::GoogleInteractions,
                json!({"status":"requires_action","steps":[
                    {"type":"function_call","id":"same","name":"read","arguments":{}},
                    {"type":"function_call","id":"same","name":"edit","arguments":{}}
                ]}),
            ),
        ];
        for (protocol, payload) in payloads {
            let mut round = Round::new(protocol, 100);
            round
                .append(&serde_json::to_vec(&payload).unwrap(), false)
                .unwrap();
            assert!(matches!(round.finish(), Err(INVALID_CALL)), "{protocol:?}");
        }
    }

    #[test]
    fn tool_limits_follow_name_and_batch_total() {
        let call = |name: &str, len: usize, id: &str| Call {
            id: id.into(),
            name: name.into(),
            arguments: "x".repeat(len),
        };
        let mut out = Output::default();
        out.call(call("read", MAX_ARGUMENTS, "r1")).unwrap();
        assert_eq!(
            out.call(call("read", MAX_ARGUMENTS + 1, "r2")),
            Err(CALL_TOO_LARGE)
        );
        assert_eq!(out.calls.len(), 1);

        let mut out = Output::default();
        out.call(call("write", MAX_ARGUMENTS + 1, "w1")).unwrap();
        out.call(call("write", MAX_WRITE_ARGUMENTS, "w2")).unwrap();
        assert_eq!(
            out.call(call("write", MAX_WRITE_ARGUMENTS + 1, "w3")),
            Err(CALL_TOO_LARGE)
        );

        let mut out = Output::default();
        out.call(call("write", 1536 * 1024, "a")).unwrap();
        out.call(call("write", 1536 * 1024, "b")).unwrap();
        assert_eq!(
            out.call(call("write", 1536 * 1024, "c")),
            Err(BATCH_TOO_LARGE)
        );
        assert_eq!(out.calls.len(), 2);
    }

    #[test]
    fn replay_accepts_over_one_mebibyte_and_caps_ten_mebibytes() {
        let mut out = Output::default();
        out.replay(Value::String("x".repeat(2 * 1024 * 1024)))
            .unwrap();
        let mut out = Output::default();
        assert_eq!(
            out.replay(Value::String("x".repeat(10 * 1024 * 1024))),
            Err("Model replay exceeded limit")
        );
        assert!(out.replay.is_none());
    }
}
