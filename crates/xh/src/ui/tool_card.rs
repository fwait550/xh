//! Compact live summaries. A missing detail never authorizes another file read.
use super::{Line, Tone, sanitize_inline, truncate_line, wrap_plain};
use crate::detail::{Detail, Preview};
use crate::protocol::ToolStatus;
use crate::protocol::safe_text;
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

    pub fn append_summary(&self, title: &mut Line, name: &str, status: ToolStatus, width: usize) {
        let Some(result) = self.result.filter(|_| status == ToolStatus::Done) else {
            return;
        };
        if let Some(Preview::Write {
            diff: Some(diff), ..
        }) = &result.preview
        {
            let plus = if diff.added == 0 {
                String::new()
            } else {
                format!("+{}", diff.added)
            };
            let minus = if diff.removed == 0 {
                String::new()
            } else {
                format!("-{}", diff.removed)
            };
            if plus.is_empty() && minus.is_empty() {
                title.push(
                    Tone::Muted,
                    &format!("  {}", truncate_line("No changes", width)),
                );
            } else if plus.len() + minus.len() < width {
                if !plus.is_empty() {
                    title.push(Tone::Success, &format!("  {plus}"));
                }
                if !minus.is_empty() {
                    title.push(
                        Tone::Error,
                        &format!("{}{minus}", if plus.is_empty() { "  " } else { " " }),
                    );
                }
            }
            return;
        }
        let text = result.text.trim_end_matches('\n');
        let mut tone = Tone::Muted;
        let summary = match &result.preview {
            Some(Preview::Directory) => {
                let mut dirs = 0;
                let mut files = 0;
                let mut more = false;
                for line in text.lines() {
                    if let Some((_, path)) = line.split_once('\t') {
                        if path.ends_with('/') {
                            dirs += 1;
                        } else {
                            files += 1;
                        }
                    } else {
                        more = true;
                    }
                }
                let mut parts = Vec::new();
                if dirs > 0 {
                    parts.push(format!(
                        "{dirs} {}",
                        if dirs == 1 {
                            "directory"
                        } else {
                            "directories"
                        }
                    ));
                }
                if files > 0 {
                    parts.push(format!(
                        "{files} {}",
                        if files == 1 { "file" } else { "files" }
                    ));
                }
                if more {
                    parts.push("…".into());
                }
                if parts.is_empty() {
                    "No entries in this range".into()
                } else {
                    parts.join(", ")
                }
            }
            Some(Preview::Write {
                created,
                lines,
                bytes,
                ..
            }) => format!(
                "{} · {lines} {} · {bytes} bytes",
                if *created { "Created" } else { "Updated" },
                if *lines == 1 { "line" } else { "lines" }
            ),
            Some(Preview::Image {
                mime,
                bytes,
                raster,
            }) => {
                let dimensions = raster
                    .as_ref()
                    .map(|pic| {
                        let (x, y) = pic.size();
                        format!(" · {x}×{y}")
                    })
                    .unwrap_or_default();
                format!("{}{dimensions} · {bytes} bytes", sanitize_inline(mime))
            }
            Some(Preview::Skill { description }) => sanitize_inline(description),
            _ if name == "read" && !self.is_skill() => {
                let count = text.lines().filter(|line| line.contains('\t')).count();
                let more = if text.ends_with("[more lines available]")
                    || text.ends_with("[line truncated]")
                {
                    "+"
                } else {
                    ""
                };
                format!(
                    "{count}{more} {}",
                    if count == 1 { "line" } else { "lines" }
                )
            }
            _ if name == "shell" => {
                tone = Tone::Success;
                let tail = shell_preview(text);
                tail.into_iter()
                    .next_back()
                    .unwrap_or_else(|| "exit 0".into())
            }
            _ => String::new(),
        };
        if !summary.is_empty() {
            title.push(tone, &format!("  {}", truncate_line(&summary, width)));
        }
    }

    pub fn failure(&self, name: &str) -> Vec<String> {
        let Some(result) = self.result else {
            return vec![];
        };
        if name == "shell" {
            return shell_preview(&result.text);
        }
        result.text.lines().take(2).map(sanitize_inline).collect()
    }

    pub fn expanded(
        &self,
        name: &str,
        status: ToolStatus,
        width: usize,
        mut push: impl FnMut(Line),
    ) {
        let meta = self.result.and_then(|r| r.preview.as_ref());
        if let Some(Preview::Write {
            diff: Some(diff), ..
        }) = meta
        {
            for (i, hunk) in diff.hunks.iter().enumerate() {
                if i > 0 {
                    push(Line::new(Tone::ToolResult, truncate_line("…", width)));
                }
                for line in &hunk.lines {
                    use crate::detail::EditLineKind::*;
                    let (sign, tone) = match line.kind {
                        Added => ("+", Tone::ToolAdded),
                        Removed => ("-", Tone::ToolRemoved),
                        Context => (" ", Tone::ToolCode),
                    };
                    let no = line.new_line.or(line.old_line).unwrap_or_default();
                    let text = format!("{sign} {no:>3}  {}", safe_text(&line.text));
                    for row in wrap_plain(&text, width) {
                        push(Line::new(tone, row));
                    }
                }
            }
            if diff.truncated {
                push(Line::new(
                    Tone::ToolResult,
                    truncate_line("… Diff preview truncated", width),
                ));
            }
            if let Some(result) = self.result
                && diff.hunks.is_empty()
            {
                push(Line::new(
                    Tone::ToolResult,
                    truncate_line(&result.text, width),
                ));
            }
            return;
        }
        let mut lines = |text: &str, tone| {
            for row in wrap_plain(&safe_text(text.trim_end_matches('\n')), width) {
                push(Line::new(tone, row));
            }
        };
        if let Some(input) = self.input {
            lines(&format!("Input   {input}"), Tone::ToolCode);
        }
        let Some(result) = self.result else {
            if status != ToolStatus::Running {
                lines("Details unavailable", Tone::ToolResult);
            }
            return;
        };
        if let Some(Preview::Image {
            raster: Some(pic),
            mime,
            ..
        }) = meta
        {
            let (x, y) = pic.size();
            lines(&format!("{mime} · {x}×{y}"), Tone::ToolResult);
            let (cols, rows) = pic.fit(width.min(120), 22);
            for y in 0..rows {
                push(super::pictures::row(pic, cols, rows, y));
            }
            return;
        }
        lines("Result", Tone::ToolResult);
        if name == "read" && status == ToolStatus::Done && meta.is_none() && !self.is_skill() {
            let args = self
                .input
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_default();
            let path = args["path"].as_str().unwrap_or_default();
            for source in super::highlight::source_lines(path, &result.text, width) {
                let mut row = Line::default();
                let mut start = 0;
                for &(end, tone) in source.runs() {
                    let tone = match tone {
                        Tone::Muted => Tone::ToolResult,
                        Tone::Success => Tone::ToolAdded,
                        Tone::Warning => Tone::ToolNumber,
                        Tone::InlineCode => Tone::ToolType,
                        Tone::Accent => Tone::ToolKeyword,
                        _ => Tone::ToolCode,
                    };
                    row.push(tone, &source.text[start..end]);
                    start = end;
                }
                push(row);
            }
        } else {
            lines(
                &result.text,
                if status == ToolStatus::Failed {
                    Tone::ToolError
                } else {
                    Tone::ToolCode
                },
            );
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
            let mut line = Line::default();
            card.append_summary(&mut line, tool, ToolStatus::Done, 100);
            assert_eq!(line.text.trim(), "Created · 2 lines · 9 bytes");
            assert!(
                !card
                    .heading(tool, ToolStatus::Done, 60)
                    .0
                    .contains("private")
            );
        }
    }
}
