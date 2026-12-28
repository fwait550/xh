//! Project completed tool batches onto one agent's model history. Only a
//! pressure-triggered sweep changes a previously sent prefix. UI and branch
//! details retain the original data. Tools always run.
use crate::provider::message::{Call, Message};
use serde_json::Value;
use std::collections::VecDeque;

const SWEEP_TOKENS: u64 = 200_000;
const OLD_RESULT_BUDGET: usize = 24 * 1024;
const OLD_CALL_BUDGET: usize = 16 * 1024;
const MIN_BYTES: usize = 256;
const EXCERPTS: usize = 6;

struct ResultRef {
    index: usize,
    round: usize,
    arguments: String,
}

/// Bookkeeping is independent of the content. Even an exact copy of a
/// truncation notice in a file can't disable shortening or trigger it twice.
#[derive(Default)]
pub(super) struct Projection {
    processed: usize,
    latest: usize,
    full: Vec<ResultRef>,
    large_calls: Vec<usize>,
    excerpts: VecDeque<usize>,
    added_bytes: usize,
    context_tokens: Option<u64>,
    previous_input: Option<u64>,
    window: Option<u64>,
}

impl Projection {
    pub fn new(window: Option<u64>) -> Self {
        Self {
            window,
            ..Self::default()
        }
    }

    /// Rebuild references before measuring new work. Replaying prior turns
    /// must not charge their duplicate tool calls to the current turn again.
    pub(super) fn resume(window: Option<u64>, history: &mut [Message]) -> Self {
        let mut projection = Self::new(window);
        projection.compact(history);
        projection
    }

    pub(super) fn break_reuse_chain(&mut self) {
        self.previous_input = None;
    }

    fn observe(&mut self, tokens: Option<u64>) {
        self.context_tokens = tokens;
    }

    // Track each conversation separately even when its meter is shared with workers.
    pub(super) fn observe_reply(
        &mut self,
        reply: &super::super::stream::Completion,
        meter: &crate::metrics::Meter,
    ) {
        self.observe(reply.context_tokens);
        let input = reply
            .input_tokens
            .filter(|&n| n > 0 && n <= i64::MAX as u64);
        if let (Some(previous), Some(current), Some(cached)) =
            (self.previous_input, input, reply.cached_tokens)
            && current >= previous
            && cached <= current
        {
            meter.cache_reuse(previous, cached);
        }
        self.previous_input = input;
    }

    // Wait for a worthwhile amount of new reclaimable data even if the
    // non-tool prefix alone is above the threshold. When usage is absent
    // (including on resume), bound growth by the bytes of actual results.
    fn under_pressure(&self) -> bool {
        let limit = self.window.filter(|&w| w > 0).map_or(SWEEP_TOKENS, |w| {
            (w - w.saturating_mul(3) / 10).min(SWEEP_TOKENS)
        });
        match self.context_tokens {
            Some(n) => n >= limit && self.added_bytes >= (limit as usize / 2).min(64 * 1024),
            None => self.added_bytes >= 3 * limit as usize,
        }
    }

    /// Called after complete batches. Replay fresh calls with their original
    /// arguments. Only older batches are eligible for pressure relief.
    pub fn compact(&mut self, history: &mut [Message]) -> (usize, usize) {
        if history.len() == self.processed {
            return (0, 0);
        }
        let mut saved = 0;
        let mut duplicates = 0;
        for index in self.processed..history.len() {
            match &history[index] {
                Message::Assistant { calls, .. } if !calls.is_empty() => {
                    let large = calls
                        .iter()
                        .filter(|c| {
                            matches!(c.name.as_str(), "write" | "edit")
                                && c.arguments.len() > OLD_CALL_BUDGET
                        })
                        .map(|c| c.arguments.len())
                        .sum::<usize>();
                    // Decide what to evict before deduplicating the new batch.
                    if self.under_pressure() {
                        let reclaimed = self.sweep(history);
                        if reclaimed != 0 {
                            self.break_reuse_chain();
                        }
                        saved += reclaimed;
                        self.added_bytes = 0;
                    }
                    self.latest = index;
                    if large > 0 {
                        self.large_calls.push(index);
                        self.added_bytes += large;
                    }
                }
                Message::Tool {
                    id,
                    name,
                    content,
                    is_error: false,
                } if content.len() >= MIN_BYTES
                    && matches!(name.as_str(), "read" | "stat" | "grep" | "glob" | "shell") =>
                {
                    let Message::Assistant { calls, .. } = &history[self.latest] else {
                        continue;
                    };
                    let Some(call) = calls.iter().find(|c| &c.id == id && &c.name == name) else {
                        continue;
                    };
                    let Ok(mut args) = serde_json::from_str::<serde_json::Value>(&call.arguments)
                    else {
                        continue;
                    };
                    // Compare the same read with or without an explicit first line.
                    // Keep the original arguments untouched for protocol replay.
                    if name == "read"
                        && args["start_line"] == 1
                        && let Some(fields) = args.as_object_mut()
                    {
                        fields.remove("start_line");
                    }
                    args.sort_all_objects();
                    let arguments = args.to_string();
                    // Compare actual bytes and canonical arguments. Keep the
                    // first full copy in place and only shorten the new result.
                    let previous = self.full.iter().rev().find(|old| {
                        old.arguments == arguments
                            && matches!(&history[old.index], Message::Tool { name: n, .. } if n == name)
                    });
                    if previous.is_some_and(|old| {
                        old.round != self.latest && history[old.index].text() == content
                    }) {
                        saved += shorten(&mut history[index], true, false);
                        duplicates += 1;
                    } else {
                        self.added_bytes += content.len();
                        self.full.push(ResultRef {
                            index,
                            round: self.latest,
                            arguments,
                        });
                    }
                }
                _ => (),
            }
        }
        self.processed = history.len();
        (saved, duplicates)
    }

    fn sweep(&mut self, history: &mut [Message]) -> usize {
        // Keep at least two preceding results so consecutive pages remain usable.
        let mut used = 0;
        let mut keep = 0;
        for entry in self.full.iter().rev() {
            used += history[entry.index].text().len();
            if used > OLD_RESULT_BUDGET && keep >= 2 {
                break;
            }
            keep += 1;
        }
        let mut saved = 0;
        for index in self.large_calls.drain(..) {
            saved += compact_calls(&mut history[index]);
        }
        for entry in self.full.drain(..self.full.len() - keep) {
            let index = entry.index;
            let excerpt = history[index].text().len() > 2048;
            saved += shorten(&mut history[index], false, excerpt);
            if excerpt {
                self.excerpts.push_back(index);
                if self.excerpts.len() > EXCERPTS
                    && let Some(old) = self.excerpts.pop_front()
                {
                    saved += shorten(&mut history[old], false, false);
                }
            }
        }
        saved
    }
}

fn compact_calls(message: &mut Message) -> usize {
    let Message::Assistant { calls, replay, .. } = message else {
        return 0;
    };
    calls
        .iter_mut()
        .map(|call| compact_call(call, replay))
        .sum()
}

pub(crate) fn is_compacted_placeholder(text: &str) -> bool {
    let s = text.trim();
    if s.contains('\n') || s.contains('\r') {
        return false;
    }
    let Some(inner) = s
        .strip_prefix("[xh compacted ")
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        return false;
    };
    let Some((key, detail)) = inner.split_once(": ") else {
        return false;
    };
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return false;
    }
    if matches!(
        detail,
        "older output" | "duplicate, see earlier result" | "duplicate, see later result"
    ) {
        return true;
    }
    let Some((bytes_part, lines_part)) = detail.split_once(", ") else {
        return false;
    };
    let Some(bytes) = bytes_part
        .strip_suffix(" bytes")
        .or_else(|| bytes_part.strip_suffix(" byte"))
    else {
        return false;
    };
    let Some(lines) = lines_part
        .strip_suffix(" lines")
        .or_else(|| lines_part.strip_suffix(" line"))
    else {
        return false;
    };
    !bytes.is_empty()
        && bytes.bytes().all(|b| b.is_ascii_digit())
        && !lines.is_empty()
        && lines.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn ensure_not_compacted_placeholder(field: &str, text: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !is_compacted_placeholder(text),
        "refused compacted placeholder in {field}: '[xh compacted …]' only summarizes omitted historical payloads; provide the actual full {field} text"
    );
    Ok(())
}

pub(crate) fn compact_call(call: &mut Call, replay: &mut Option<Value>) -> usize {
    if !matches!(call.name.as_str(), "write" | "edit") || call.arguments.len() < OLD_CALL_BUDGET {
        return 0;
    }
    let Ok(mut value) = serde_json::from_str::<Value>(&call.arguments) else {
        return 0;
    };
    if !value.is_object() {
        return 0;
    }
    let mut changed = false;
    shrink_value(None, &mut value, &mut changed);
    if !changed {
        return 0;
    }
    let compacted = value.to_string();
    if compacted.len() >= call.arguments.len() {
        return 0;
    }
    let old = std::mem::replace(&mut call.arguments, compacted.clone());
    old.len() - compacted.len() + compact_replay(replay, call, &value, &compacted)
}

fn shrink_value(label: Option<&str>, value: &mut Value, changed: &mut bool) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                shrink_value(Some(key), child, changed);
            }
        }
        Value::Array(items) => {
            for item in items {
                shrink_value(label, item, changed);
            }
        }
        Value::String(text)
            if matches!(label, Some("content" | "old_string" | "new_string"))
                && text.len() >= OLD_CALL_BUDGET =>
        {
            let bytes = text.len();
            let lines = text.lines().count().max(1);
            let key = label.unwrap_or("argument");
            *text = format!("[xh compacted {key}: {bytes} bytes, {lines} lines]");
            *changed = true;
        }
        _ => {}
    }
}

fn json_len(value: &Value) -> usize {
    serde_json::to_string(value).map_or(0, |text| text.len())
}

fn compact_replay(replay: &mut Option<Value>, call: &Call, args: &Value, encoded: &str) -> usize {
    let Some(Value::Array(items)) = replay.as_mut() else {
        return 0;
    };
    let mut saved = 0;
    for item in items {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        match object.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                if object.get("call_id").and_then(Value::as_str) == Some(&call.id)
                    && object.get("name").and_then(Value::as_str) == Some(&call.name)
                    && let Some(arguments) = object.get_mut("arguments")
                    && let Some(old) = arguments.as_str()
                {
                    let old = old.len();
                    *arguments = Value::String(encoded.to_string());
                    saved += old.saturating_sub(encoded.len());
                }
            }
            Some("tool_use") => {
                if object.get("id").and_then(Value::as_str) == Some(&call.id)
                    && object.get("name").and_then(Value::as_str) == Some(&call.name)
                    && let Some(input) = object.get_mut("input")
                {
                    let old = json_len(input);
                    *input = args.clone();
                    saved += old.saturating_sub(json_len(input));
                }
            }
            _ => {
                if let Some(function) = object
                    .get_mut("functionCall")
                    .and_then(Value::as_object_mut)
                    && function.get("name").and_then(Value::as_str) == Some(&call.name)
                    && function
                        .get("id")
                        .and_then(Value::as_str)
                        .is_none_or(|id| id == call.id)
                    && let Some(function_args) = function.get_mut("args")
                {
                    let old = json_len(function_args);
                    *function_args = args.clone();
                    saved += old.saturating_sub(json_len(function_args));
                }
            }
        }
    }
    saved
}

fn shorten(message: &mut Message, duplicate: bool, excerpt: bool) -> usize {
    let Message::Tool { name, content, .. } = message else {
        return 0;
    };
    // The tool result itself still carries its protocol call ID.
    let reason = if duplicate {
        "duplicate, see earlier result"
    } else {
        "older output"
    };
    let hint = if name == "shell" {
        "Do not repeat commands with side effects."
    } else {
        "Re-read only if needed."
    };
    let mut note = format!("[xh compacted {name}: {reason}] {hint}");
    if excerpt {
        let head = content.floor_char_boundary(1024);
        let tail = content.ceil_char_boundary(content.len() - 512);
        note.push('\n');
        note.push_str(&content[..head]);
        note.push_str("\n[…]\n");
        note.push_str(&content[tail..]);
    } else if name == "read"
        && let Some(last) = content.lines().next_back()
        && last.starts_with("edit_range: ")
        && last.len() < 96
    {
        note.push('\n');
        note.push_str(last);
    }
    let saved = content.len().saturating_sub(note.len());
    if saved > 0 {
        *content = note;
    }
    saved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::message::{Call, Part};
    use serde_json::json;

    fn append(h: &mut Vec<Message>, name: &str, args: &str, text: &str, error: bool) {
        let id = h.len().to_string();
        let call = Call {
            id: id.clone(),
            name: name.into(),
            arguments: args.into(),
        };
        h.push(Message::Assistant {
            text: String::new(),
            calls: vec![call],
            replay: Some(json!({"signature":"preserve"})),
        });
        h.push(Message::Tool {
            id,
            name: name.into(),
            content: text.into(),
            is_error: error,
        });
    }

    #[test]
    fn duplicates_require_the_same_arguments_and_bytes() {
        let mut projection = Projection::default();
        let mut h = vec![];
        let a = "私有🙂\n".repeat(400);
        append(&mut h, "read", r#"{"path":"a","start_line":1}"#, &a, false);
        append(&mut h, "read", r#"{"path":"b","start_line":1}"#, &a, false);
        append(
            &mut h,
            "read",
            r#"{"path":"a","start_line":1}"#,
            &"changed".repeat(200),
            false,
        );
        assert_eq!(projection.compact(&mut h), (0, 0));
        append(
            &mut h,
            "read",
            r#"{ "start_line":1, "path":"a" }"#,
            &a,
            false,
        );
        // Returning to a previous version is a change, not a duplicate of
        // the most recent observation. Only a subsequent equal read folds.
        assert_eq!(projection.compact(&mut h), (0, 0));
        append(&mut h, "read", r#"{"path":"a","start_line":1}"#, &a, false);
        let before = serde_json::to_value(&h).unwrap();
        let (saved, dup) = projection.compact(&mut h);
        assert_eq!(dup, 1);
        assert_eq!(saved, a.len() - h[9].text().len());
        assert!(h[9].text().contains("duplicate, see earlier result"));
        assert_eq!(h[7].text(), a);
        let mut after = serde_json::to_value(&h).unwrap();
        after[9]["Tool"]["content"] = json!(a);
        assert_eq!(before, after);
        assert_eq!(projection.compact(&mut h), (0, 0));
    }

    #[test]
    fn preserves_small_results_guards_and_command_identity() {
        let mut projection = Projection::default();
        let mut h = vec![];
        let text = format!(
            "{}\nedit_range: 1:180:0123456789abcdef\n",
            "文".repeat(1000)
        );
        for _ in 0..2 {
            append(&mut h, "shell", r#"{"command":"test"}"#, "short", false);
            append(
                &mut h,
                "read",
                r#"{"path":"lib.rs","for_edit":true}"#,
                &text,
                false,
            );
        }
        assert_eq!(projection.compact(&mut h).1, 1);
        assert!(h[3].text().contains("edit_range: 1:180:0123456789abcdef"));
        assert_eq!(h[1].text(), "short");
        for command in ["one", "two", "one"] {
            append(
                &mut h,
                "shell",
                &json!({"command":command}).to_string(),
                &text,
                false,
            );
        }
        assert_eq!(projection.compact(&mut h).1, 1);
        assert_eq!(h[9].text(), text);
        assert_eq!(h[11].text(), text);
        assert!(h[13].text().contains("side effects"));
    }

    #[test]
    fn keeps_sent_prefix_until_pressure_then_rebuilds_once() {
        for (window, limit) in [(Some(872_000), 200_000), (Some(128_000), 89_600)] {
            let mut projection = Projection::new(window);
            let mut h = vec![];
            let page = "x".repeat(16 * 1024);
            for i in 0..8 {
                projection.observe(Some(limit - 1));
                append(
                    &mut h,
                    "read",
                    &json!({"path": i}).to_string(),
                    &page,
                    false,
                );
                assert_eq!(projection.compact(&mut h), (0, 0));
            }
            projection.observe(Some(limit));
            projection.previous_input = Some(80_000);
            append(&mut h, "read", r#"{"path":0}"#, &page, false);
            let (saved, duplicates) = projection.compact(&mut h);
            assert!(saved > 0);
            assert!(projection.previous_input.is_none());
            assert_eq!(duplicates, 0);
            assert!(h[1].text().contains("older output"));
            assert_eq!(h.last().unwrap().text(), page);
            let sent = serde_json::to_value(&h).unwrap();
            projection.observe(Some(limit + 10));
            projection.previous_input = Some(90_000);
            append(&mut h, "read", r#"{"path":9}"#, &page, false);
            assert_eq!(projection.compact(&mut h), (0, 0));
            assert_eq!(projection.previous_input, Some(90_000));
            assert_eq!(serde_json::to_value(&h[..h.len() - 2]).unwrap(), sent);
        }
    }

    #[test]
    fn limits_old_excerpts_ignores_fake_markers_and_keeps_the_entire_latest_batch() {
        let mut projection = Projection::default();
        let mut h = vec![];
        let text = format!(
            "[xh compacted read: older output] {}end",
            "字🙂".repeat(5000)
        );
        for i in 0..25 {
            append(
                &mut h,
                "read",
                &json!({"path":i.to_string()}).to_string(),
                &text,
                false,
            );
            projection.compact(&mut h);
        }
        assert_eq!(projection.excerpts.len(), EXCERPTS);
        assert!(h[1].text().len() < MIN_BYTES);
        let last_excerpt = *projection.excerpts.back().unwrap();
        assert!(h[last_excerpt].text().ends_with("end") && h[last_excerpt].text().contains("[…]"));
        assert_eq!(h[47].text(), text);
        assert_eq!(h[49].text(), text);
        let calls: Vec<_> = (1..=5)
            .map(|i| Call {
                id: format!("b{i}"),
                name: "grep".into(),
                arguments: "{}".into(),
            })
            .collect();
        h.push(Message::Assistant {
            text: String::new(),
            calls: calls.clone(),
            replay: None,
        });
        for c in calls {
            h.push(Message::Tool {
                id: c.id,
                name: c.name,
                content: text.clone(),
                is_error: false,
            });
        }
        let batch = serde_json::to_value(&h[50..]).unwrap();
        projection.compact(&mut h);
        assert_eq!(batch, serde_json::to_value(&h[50..]).unwrap());
    }

    #[test]
    fn effects_errors_images_and_signatures_are_untouched() {
        let mut h = vec![Message::User(vec![Part::Image {
            mime: "image/png".into(),
            data: "QUJD".into(),
        }])];
        for tool in [
            "write",
            "edit",
            "subagent",
            "skill",
            "mcp__pipe__tool",
            "read",
        ] {
            append(
                &mut h,
                tool,
                "{}",
                &"long text\n".repeat(6000),
                tool == "read",
            );
        }
        let before = serde_json::to_value(&h).unwrap();
        assert_eq!(Projection::default().compact(&mut h), (0, 0));
        assert_eq!(before, serde_json::to_value(&h).unwrap());
    }

    #[test]
    fn preserves_large_arguments_until_pressure_then_compacts_older_calls() {
        let mut projection = Projection::default();
        let mut h = vec![];
        let content = "pub fn line() {}\n".repeat(4000);
        let old_string = "旧代码🙂\n".repeat(4000);
        let new_string = "新代码🙂\n".repeat(4000);
        let write = json!({"path":"src/big.rs", "content":content}).to_string();
        let edit = json!({
            "path":"src/big.rs",
            "old_string":old_string,
            "new_string":new_string,
            "replace_all":true,
        })
        .to_string();
        append(&mut h, "write", &write, "written", false);
        assert_eq!(projection.compact(&mut h), (0, 0));
        append(&mut h, "edit", &edit, "edited", false);
        let before = serde_json::to_value(&h).unwrap();
        assert_eq!(projection.compact(&mut h), (0, 0));
        assert_eq!(serde_json::to_value(&h).unwrap(), before);
        projection.observe(Some(SWEEP_TOKENS));
        append(&mut h, "write", &write, "new write", false);
        let (saved, duplicates) = projection.compact(&mut h);
        assert_eq!(duplicates, 0);
        assert!(saved > content.len() + old_string.len());
        let Message::Assistant { calls, .. } = &h[4] else {
            unreachable!()
        };
        assert_eq!(calls[0].arguments, write);
        let Message::Assistant { calls, replay, .. } = &h[0] else {
            unreachable!();
        };
        assert_eq!(calls[0].id, "0");
        assert_eq!(calls[0].name, "write");
        let arguments: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(arguments["path"], "src/big.rs");
        let content_summary = arguments["content"].as_str().unwrap();
        assert!(content_summary.contains("content:"));
        assert!(content_summary.contains(&format!("{} bytes", content.len())));
        assert!(content_summary.contains("4000 lines"));
        assert_eq!(replay, &Some(json!({"signature":"preserve"})));
        let Message::Tool { id, content, .. } = &h[1] else {
            unreachable!();
        };
        assert_eq!(id, "0");
        assert_eq!(content, "written");
        let Message::Assistant { calls, .. } = &h[2] else {
            unreachable!();
        };
        assert_eq!(calls[0].id, "2");
        assert_eq!(calls[0].name, "edit");
        let arguments: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(arguments["path"], "src/big.rs");
        assert_eq!(arguments["replace_all"], true);
        let old_summary = arguments["old_string"].as_str().unwrap();
        let new_summary = arguments["new_string"].as_str().unwrap();
        assert!(old_summary.contains(&format!("{} bytes", old_string.len())));
        assert!(new_summary.contains(&format!("{} bytes", new_string.len())));
        assert_eq!(h[3].text(), "edited");
        assert_eq!(projection.compact(&mut h), (0, 0));
    }

    #[test]
    fn replay_items_follow_compacted_arguments_for_each_protocol() {
        let large = format!("unique-full-content {}", "z".repeat(40_000));
        let args = json!({"path":"src/secret.rs", "content":large}).to_string();
        let call = Call {
            id: "old-call".into(),
            name: "write".into(),
            arguments: args.clone(),
        };
        let next = Call {
            id: "next-call".into(),
            name: "read".into(),
            arguments: r#"{"path":"next"}"#.into(),
        };
        let tool = |call: &Call| Message::Tool {
            id: call.id.clone(),
            name: call.name.clone(),
            content: "ok".into(),
            is_error: false,
        };
        let compact_after_replay = |h: &mut Vec<Message>| {
            let mut projection = Projection::new(Some(64_000));
            assert_eq!(projection.compact(h), (0, 0));
            projection.observe(Some(48_000));
            h.push(Message::User(vec![Part::Text("next".into())]));
            h.push(Message::Assistant {
                text: String::new(),
                calls: vec![next.clone()],
                replay: None,
            });
            h.push(tool(&next));
            assert!(projection.compact(h).0 > 0);
        };

        let mut responses = vec![Message::Assistant {
            text: String::new(),
            calls: vec![call.clone()],
            replay: Some(json!([
                {"type":"reasoning", "encrypted_content":"opaque"},
                {"type":"function_call", "call_id":"old-call", "name":"write", "arguments":args},
            ])),
        }];
        responses.push(tool(&call));
        compact_after_replay(&mut responses);
        let Message::Assistant { calls, replay, .. } = &responses[0] else {
            unreachable!();
        };
        let compacted = calls[0].arguments.clone();
        let replay = replay.as_ref().unwrap().as_array().unwrap();
        assert_eq!(replay[0]["encrypted_content"], "opaque");
        assert_eq!(replay[1]["call_id"], "old-call");
        assert_eq!(replay[1]["name"], "write");
        assert_eq!(replay[1]["arguments"].as_str(), Some(compacted.as_str()));
        let body = crate::provider::responses::encode("m", &responses, &[], None, false).unwrap();
        let encoded = body.to_string();
        assert!(!encoded.contains("unique-full-content"));
        assert!(encoded.contains("[xh compacted content:"));

        let mut anthropic = vec![Message::Assistant {
            text: String::new(),
            calls: vec![call.clone()],
            replay: Some(json!([
                {"type":"thinking", "thinking":"t", "signature":"sig"},
                {"type":"tool_use", "id":"old-call", "name":"write", "input":json!({"path":"src/secret.rs", "content":format!("unique-full-content {}", "z".repeat(40_000))})},
            ])),
        }];
        anthropic.push(tool(&call));
        compact_after_replay(&mut anthropic);
        let Message::Assistant { calls, replay, .. } = &anthropic[0] else {
            unreachable!();
        };
        let compacted_value: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        let replay = replay.as_ref().unwrap().as_array().unwrap();
        assert_eq!(replay[0]["signature"], "sig");
        assert_eq!(replay[1]["id"], "old-call");
        assert_eq!(replay[1]["name"], "write");
        assert_eq!(replay[1]["input"], compacted_value);
        assert_eq!(replay[1]["input"]["path"], "src/secret.rs");
        let body = crate::provider::anthropic::encode("m", &anthropic, &[], None, false).unwrap();
        let encoded = body.to_string();
        assert!(!encoded.contains("unique-full-content"));
        assert!(encoded.contains("[xh compacted content:"));

        let mut gemini = vec![Message::Assistant {
            text: String::new(),
            calls: vec![call.clone()],
            replay: Some(json!([
                {"text":"writing"},
                {"functionCall":{"id":"old-call", "name":"write", "args":json!({"path":"src/secret.rs", "content":format!("unique-full-content {}", "z".repeat(40_000))})}, "thoughtSignature":"sig"},
            ])),
        }];
        gemini.push(tool(&call));
        compact_after_replay(&mut gemini);
        let Message::Assistant { calls, replay, .. } = &gemini[0] else {
            unreachable!();
        };
        let compacted_value: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        let replay = replay.as_ref().unwrap().as_array().unwrap();
        assert_eq!(replay[0]["text"], "writing");
        assert_eq!(replay[1]["functionCall"]["id"], "old-call");
        assert_eq!(replay[1]["functionCall"]["name"], "write");
        assert_eq!(replay[1]["functionCall"]["args"], compacted_value);
        assert_eq!(replay[1]["thoughtSignature"], "sig");
        let body = crate::provider::gemini::encode("m", &gemini, &[], None, false).unwrap();
        let encoded = body.to_string();
        assert!(!encoded.contains("unique-full-content"));
        assert!(encoded.contains("[xh compacted content:"));

        let mut completion = vec![Message::Assistant {
            text: String::new(),
            calls: vec![call.clone()],
            replay: None,
        }];
        completion.push(tool(&call));
        compact_after_replay(&mut completion);
        let body = crate::provider::completion::encode("m", &completion, &[], None, true, false);
        let encoded = body.to_string();
        assert!(!encoded.contains("unique-full-content"));
        assert!(encoded.contains("[xh compacted content:"));
    }

    #[test]
    fn never_compacts_non_file_calls_or_small_write_and_edit_arguments() {
        let mut projection = Projection::default();
        let mut h = vec![];
        let cases = [
            (
                "shell",
                json!({"command": "echo ".to_owned() + &"a".repeat(500)}).to_string(),
            ),
            (
                "shell",
                json!({"command": "echo ".to_owned() + &"b".repeat(20 * 1024)}).to_string(),
            ),
            (
                "subagent",
                json!({"action": "message", "name": "worker", "message": "m".repeat(2 * 1024)})
                    .to_string(),
            ),
            (
                "subagent",
                json!({"action": "message", "name": "worker", "message": "n".repeat(25 * 1024)})
                    .to_string(),
            ),
            (
                "grep",
                json!({"pattern": "p".repeat(1024), "path": "crates"}).to_string(),
            ),
            (
                "write",
                json!({"path": "src/small.rs", "content": "x".repeat(4 * 1024)}).to_string(),
            ),
            (
                "edit",
                json!({
                    "path": "src/small.rs",
                    "old_string": "y".repeat(4 * 1024),
                    "new_string": "z".repeat(4 * 1024),
                    "edit_range": "1:100:0123456789abcdef"
                })
                .to_string(),
            ),
        ];

        for (name, args) in &cases {
            let mut call = Call {
                id: "direct".into(),
                name: (*name).into(),
                arguments: args.clone(),
            };
            let mut replay = Some(json!([
                {"type": "function_call", "call_id": "direct", "name": name, "arguments": args}
            ]));
            assert_eq!(compact_call(&mut call, &mut replay), 0, "tool={name}");
            assert_eq!(call.arguments, *args, "tool={name}");
            append(&mut h, name, args, "ok", false);
        }

        assert_eq!(projection.compact(&mut h), (0, 0));
        for (idx, (_, expected_args)) in cases.iter().enumerate() {
            let Message::Assistant { calls, .. } = &h[idx * 2] else {
                unreachable!();
            };
            assert_eq!(calls[0].arguments, *expected_args);
        }
    }

    #[test]
    fn detects_exact_compacted_placeholders_without_false_positives() {
        for placeholder in [
            "[xh compacted command: 272 bytes, 1 lines]",
            "  [xh compacted message: 1561 bytes, 26 lines]\n",
            "[xh compacted content: 40000 bytes, 1 lines]",
            "[xh compacted old_string: 16384 bytes, 1 line]",
            "[xh compacted read: older output]",
            "[xh compacted shell: duplicate, see earlier result]",
            "[xh compacted shell: duplicate, see later result]",
        ] {
            assert!(is_compacted_placeholder(placeholder), "{placeholder:?}");
            let err = ensure_not_compacted_placeholder("command", placeholder).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("refused compacted placeholder in command"),
                "{msg}"
            );
            assert!(
                msg.contains("provide the actual full command text"),
                "{msg}"
            );
        }

        for legitimate in [
            r#"rg -n "xh compacted" crates/"#,
            "grep '[xh compacted command: 272 bytes, 1 lines]' foo.txt",
            "echo \"[xh compacted message: 100 bytes, 1 lines]\"",
            "[xh compacted command: 272 bytes, 1 lines]\nlet x = 1;",
            "[xh compacted command: 272 bytes, 1 lines] && echo ok",
            "assert!(encoded.contains(\"[xh compacted content:\"));",
            "[xh compacted : 10 bytes, 1 lines]",
            "[xh compacted bad key: 10 bytes, 1 lines]",
            "[xh compacted command: abc bytes, 1 lines]",
            "",
        ] {
            assert!(!is_compacted_placeholder(legitimate), "{legitimate:?}");
            assert!(
                ensure_not_compacted_placeholder("command", legitimate).is_ok(),
                "{legitimate:?}"
            );
        }
    }
}
