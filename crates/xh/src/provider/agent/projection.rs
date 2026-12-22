//! Shorten old results in one agent's append-only model history. The UI and
//! branch details retain their original data. No result is used as a cache.
use crate::provider::message::Message;
use std::collections::{HashSet, VecDeque};

const OLD_RESULT_BUDGET: usize = 24 * 1024;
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
    excerpts: VecDeque<usize>,
}

impl Projection {
    /// Run once after a complete batch (including all its tool replies).
    pub fn compact(&mut self, history: &mut [Message]) -> (usize, usize) {
        if history.len() == self.processed {
            return (0, 0);
        }
        let mut calls = &[][..];
        for (index, message) in history.iter().enumerate().skip(self.processed) {
            match message {
                Message::Assistant { calls: batch, .. } if !batch.is_empty() => {
                    self.latest = index;
                    calls = batch;
                }
                Message::Tool {
                    id,
                    name,
                    content,
                    is_error: false,
                } if content.len() >= MIN_BYTES
                    && matches!(name.as_str(), "read" | "stat" | "grep" | "glob" | "shell") =>
                {
                    let Some(call) = calls.iter().find(|c| &c.id == id && &c.name == name) else {
                        continue;
                    };
                    let Ok(mut args) = serde_json::from_str::<serde_json::Value>(&call.arguments)
                    else {
                        continue;
                    };
                    args.sort_all_objects();
                    self.full.push(ResultRef {
                        index,
                        round: self.latest,
                        arguments: args.to_string(),
                    });
                }
                _ => (),
            }
        }
        self.processed = history.len();
        // Only visit results still kept in full. Compare both the operation and
        // actual bytes, so edits and external changes are visible immediately.
        let mut seen = HashSet::new();
        let mut used = 0;
        let mut changes = Vec::new();
        for entry in self.full.iter().rev() {
            let Message::Tool { name, content, .. } = &history[entry.index] else {
                continue;
            };
            let duplicate = !seen.insert((name, &entry.arguments, content));
            if entry.round == self.latest {
                continue;
            }
            if !duplicate {
                used += content.len();
                // Consecutive pages must be usable together even for a single very long line.
                if used <= OLD_RESULT_BUDGET || seen.len() <= 2 {
                    continue;
                }
            }
            changes.push((entry.index, duplicate));
        }
        if changes.is_empty() {
            return (0, 0);
        }
        let mut saved = 0;
        let mut duplicates = 0;
        // Visit oldest first. Bound the number of excerpts too, otherwise a
        // run with many different files would keep growing by a page per call.
        self.full.retain(|entry| {
            let Some(&(index, duplicate)) = changes.last() else {
                return true;
            };
            if entry.index != index {
                return true;
            }
            changes.pop();
            let excerpt = !duplicate && history[index].text().len() > 2048;
            saved += shorten(&mut history[index], duplicate, excerpt);
            duplicates += usize::from(duplicate);
            if excerpt {
                self.excerpts.push_back(index);
                if self.excerpts.len() > EXCERPTS
                    && let Some(old) = self.excerpts.pop_front()
                {
                    saved += shorten(&mut history[old], false, false);
                }
            }
            false
        });
        (saved, duplicates)
    }
}

fn shorten(message: &mut Message, duplicate: bool, excerpt: bool) -> usize {
    let Message::Tool { name, content, .. } = message else {
        return 0;
    };
    // The tool result itself still carries its protocol call ID.
    let reason = if duplicate {
        "duplicate, see later result"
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
        let before = serde_json::to_value(&h).unwrap();
        let (saved, dup) = projection.compact(&mut h);
        assert_eq!(dup, 1);
        assert_eq!(saved, a.len() - h[1].text().len());
        assert!(h[1].text().starts_with("[xh compacted read"));
        assert_eq!(h[7].text(), a);
        let mut after = serde_json::to_value(&h).unwrap();
        after[1]["Tool"]["content"] = json!(a);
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
        assert!(h[9].text().contains("side effects"));
        assert_eq!(h[11].text(), text);
        assert_eq!(h[13].text(), text);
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
        assert!(h[45].text().ends_with("end") && h[45].text().contains("[…]"));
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
}
