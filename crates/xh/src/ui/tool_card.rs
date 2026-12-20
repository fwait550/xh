//! Compact live summaries. A missing detail never authorizes another file read.
use super::{sanitize_inline, truncate_line};
use crate::detail::{Detail, Preview};
use crate::protocol::ToolStatus;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct ToolDetails<'a> {
    pub input: Option<&'a str>,
    pub result: Option<&'a Detail>,
}

impl ToolDetails<'_> {
    pub fn category<'a>(&self, tool: &'a str) -> &'a str {
        match tool {
            "delegate" => "agent",
            "read" if self.is_skill() => "skill",
            "read" => "read",
            _ if tool.starts_with("mcp__") => "mcp",
            _ => tool,
        }
    }

    fn is_skill(&self) -> bool {
        let args = self
            .input
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or_default();
        args["skill"].is_string()
            || matches!(
                self.result.and_then(|d| d.preview.as_ref()),
                Some(Preview::Skill { .. })
            )
    }

    // Return the byte boundary between the tool name and its arguments as well
    // as the text, so styling never has to parse the visible label again.
    pub fn heading(&self, tool: &str, status: ToolStatus, width: usize) -> (String, usize) {
        let args = self
            .input
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or_default();
        let meta = self.result.and_then(|d| d.preview.as_ref());
        let (name, target) = match tool {
            "delegate" => {
                let agent = &args["agent"];
                let name = agent["name"].as_str().unwrap_or_default();
                let action = agent["action"].as_str().unwrap_or_default();
                (
                    "agent",
                    [name, action]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · "),
                )
            }
            "read" if args["skill"].is_string() || matches!(meta, Some(Preview::Skill { .. })) => (
                "skill",
                args["skill"].as_str().unwrap_or_default().to_owned(),
            ),
            "read" | "edit" | "write" => {
                let path = match meta {
                    Some(Preview::Write { path, .. }) => path.as_str(),
                    _ => args["path"].as_str().unwrap_or_default(),
                };
                let mut target = path.to_owned();
                if matches!(meta, Some(Preview::Directory))
                    && !matches!(path, "." | "")
                    && !path.ends_with('/')
                {
                    target.push('/');
                }
                if !path.is_empty()
                    && tool == "read"
                    && !matches!(meta, Some(Preview::Image { .. }))
                {
                    match (args["start_line"].as_u64(), args["end_line"].as_u64()) {
                        (from, Some(to)) => {
                            target.push_str(&format!(":{}-{to}", from.unwrap_or(1)))
                        }
                        (Some(from), None) => target.push_str(&format!(":{from}-")),
                        _ => (),
                    }
                }
                (tool, target)
            }
            "shell" => (
                tool,
                args["command"].as_str().unwrap_or_default().to_owned(),
            ),
            _ => match tool.strip_prefix("mcp__") {
                Some(id) => ("mcp", id.replacen("__", "/", 1)),
                None => (tool, String::new()),
            },
        };
        let state = match status {
            ToolStatus::Done => "",
            ToolStatus::Failed => " · failed",
            ToolStatus::Stopped => " · stopped",
            ToolStatus::Running if matches!(meta, Some(Preview::Background)) => " · background",
            ToolStatus::Running => " · running",
        };
        let target = sanitize_inline(&target);
        let mut title = if target.is_empty() {
            name.to_owned()
        } else {
            format!("{name} {target}")
        };
        if !state.is_empty() && width < state.width() + name.width() {
            title = truncate_line(state.trim_start_matches(" · "), width);
            return (title, 0);
        }
        title = truncate_line(&title, width - state.width());
        let split = if title.starts_with(name) {
            name.len()
        } else {
            title.len()
        };
        title.push_str(state);
        (title, split)
    }

    pub fn summary(&self, name: &str, status: ToolStatus) -> Vec<String> {
        let Some(result) = self.result else {
            return vec![];
        };
        let text = result.text.trim_end();
        if matches!(result.preview, Some(Preview::Background)) {
            return vec![];
        }
        if name == "shell" {
            return shell_preview(text);
        }
        if status == ToolStatus::Failed {
            return text.lines().take(3).map(sanitize_inline).collect();
        }
        match &result.preview {
            Some(Preview::Directory) => {
                let mut entries = text.lines().map(|s| match s.split_once('\t') {
                    Some((number, file)) if number.parse::<usize>().is_ok() => file,
                    _ => s,
                });
                let mut rows: Vec<_> = entries.by_ref().take(20).map(sanitize_inline).collect();
                if entries.next().is_some() {
                    rows.push("…".into());
                }
                if rows.is_empty() {
                    rows.push("No entries in this range".into());
                }
                rows
            }
            Some(Preview::Write {
                created,
                lines,
                bytes,
                ..
            }) => {
                let verb = if *created { "Created" } else { "Updated" };
                let unit = if *lines == 1 { "line" } else { "lines" };
                vec![format!("{verb} · {lines} {unit} · {bytes} bytes")]
            }
            Some(Preview::Image {
                mime,
                bytes,
                raster,
            }) => {
                let dims = raster
                    .as_ref()
                    .map(|pic| {
                        let (x, y) = pic.size();
                        format!(" · {x}×{y}")
                    })
                    .unwrap_or_default();
                vec![format!("{}{dims} · {bytes} bytes", sanitize_inline(mime))]
            }
            Some(Preview::Skill { description }) if !description.is_empty() => {
                vec![sanitize_inline(description)]
            }
            _ => vec![],
        }
    }
}

// Keep the exit status on failure and the tail of command output. Preserve the
// exact stdout/stderr envelope in the expanded result and in model context.
fn shell_preview(text: &str) -> Vec<String> {
    let text = text.strip_prefix("Tool error: ").unwrap_or(text);
    let Some((exit, body)) = text.split_once("\nstdout:\n") else {
        return text.lines().take(3).map(sanitize_inline).collect();
    };
    let mut rows = Vec::new();
    if exit != "exit code: 0" {
        rows.push(sanitize_inline(exit));
    }
    let (out, err) = body.split_once("\nstderr:").unwrap_or((body, ""));
    let mut tail = out
        .lines()
        .chain(err.lines())
        .rev()
        .filter(|s| !s.trim().is_empty());
    let lines: Vec<_> = tail.by_ref().take(6).map(sanitize_inline).collect();
    if tail.next().is_some() {
        rows.push("…".into());
    }
    rows.extend(lines.into_iter().rev());
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn collapsed_headers_do_not_copy_unrelated_arguments_or_cut_unicode() {
        for (name, input, expected) in [
            (
                "delegate",
                r#"{"agent":{"action":"message","name":"dev","message":"private"}}"#,
                "agent dev · message",
            ),
            (
                "read",
                r#"{"path":"中文.txt","end_line":5}"#,
                "read 中文.txt:1-5",
            ),
            (
                "mcp__docs__query",
                r#"{"query":"private"}"#,
                "mcp docs/query",
            ),
            ("edit", r#"{"path":"log","content":"private"}"#, "edit log"),
            ("write", r#"{"content":"private""#, "write"),
            ("shell", r#"{"command":"ls\u001b\n."}"#, "shell ls ."),
        ] {
            let card = ToolDetails {
                input: Some(input),
                ..Default::default()
            };
            assert_eq!(card.heading(name, ToolStatus::Done, 60).0, expected);
            for width in 1..60 {
                for status in [
                    ToolStatus::Done,
                    ToolStatus::Failed,
                    ToolStatus::Running,
                    ToolStatus::Stopped,
                ] {
                    let (title, split) = card.heading(name, status, width);
                    assert!(title.width() <= width && title.is_char_boundary(split));
                    assert!(!title.contains("private") && !title.chars().any(char::is_control));
                }
            }
        }
    }

    #[test]
    fn categories_aggregate_repeated_tools() {
        let skill = ToolDetails {
            input: Some(r#"{"skill":"demo"}"#),
            ..Default::default()
        };
        let delegated = ToolDetails {
            input: Some(r#"{"agent":{"name":"dev","action":"message"}}"#),
            ..Default::default()
        };
        for (card, tool, expected) in [
            (&skill, "read", "skill"),
            (&delegated, "delegate", "agent"),
            (&ToolDetails::default(), "read", "read"),
            (&ToolDetails::default(), "edit", "edit"),
            (&ToolDetails::default(), "write", "write"),
            (&ToolDetails::default(), "shell", "shell"),
            (&ToolDetails::default(), "mcp__docs__query", "mcp"),
            (&ToolDetails::default(), "custom", "custom"),
        ] {
            assert_eq!(card.category(tool), expected);
        }
    }

    #[test]
    fn edit_and_historical_write_keep_names_and_preview_paths() {
        let detail = Detail {
            at: crate::protocol::Anchor::default(),
            turn: "t".into(),
            kind: crate::detail::Kind::Result(0),
            preview: Some(Preview::Write {
                path: "log".into(),
                created: true,
                lines: 2,
                bytes: 9,
                diff: None,
            }),
            text: "Wrote 9 bytes".into(),
            started_ms: None,
            elapsed_ms: None,
        };
        for (tool, expected) in [("edit", "edit log"), ("write", "write log")] {
            let card = ToolDetails {
                input: Some(r#"{"path":"log","content":"private"}"#),
                result: Some(&detail),
            };
            assert_eq!(card.heading(tool, ToolStatus::Done, 60).0, expected);
            assert_eq!(
                card.summary(tool, ToolStatus::Done),
                ["Created · 2 lines · 9 bytes"]
            );
            assert!(
                !card
                    .heading(tool, ToolStatus::Done, 60)
                    .0
                    .contains("private")
            );
        }
    }
}
