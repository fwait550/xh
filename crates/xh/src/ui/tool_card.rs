//! Compact live summaries. A missing detail never authorizes another file read.
use super::{Line, Tone, sanitize_inline, truncate_line, wrap_plain};
use crate::detail::{Detail, EditDiff, Preview};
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
    pub fn category(tool: &str) -> &str {
        match tool {
            "subagent" => "agent",
            "grep" | "glob" => "search",
            _ if tool.starts_with("mcp__") => "mcp",
            _ => tool,
        }
    }

    // Return the byte boundary between the tool name and its arguments as well
    // as the text, so styling never has to parse the visible label again.
    pub fn heading(&self, tool: &str, status: ToolStatus, width: usize) -> (String, usize) {
        let input = self.input.unwrap_or_default();
        let meta = self.result.and_then(|d| d.preview.as_ref());
        // A large write is truncated in the call preview. Prefer executor
        // metadata for paths instead of parsing its body while rendering.
        let args = || {
            if input.len() > 64 * 1024 && matches!(tool, "write" | "edit") {
                return Value::Null;
            }
            serde_json::from_str::<Value>(input).unwrap_or_default()
        };
        let (name, target) = match tool {
            "subagent" => {
                let args = args();
                let mut agent = args["name"].as_str().unwrap_or_default().to_owned();
                let action = args["action"].as_str().unwrap_or_default();
                if agent.is_empty() && action == "close" {
                    agent = args["agents"]
                        .as_array()
                        .map(|list| {
                            list.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                }
                ("agent", agent_target(&agent, action))
            }
            "skill" => (
                "skill",
                args()["name"].as_str().unwrap_or_default().to_owned(),
            ),
            "read" => {
                let args = args();
                let path = match meta {
                    Some(Preview::Write { path, .. }) => path.clone(),
                    _ => args["path"].as_str().unwrap_or_default().to_owned(),
                };
                let mut target = path.clone();
                if let Some(files) = args["files"].as_array()
                    && let Some(first) = files.first().and_then(|item| item["path"].as_str())
                {
                    target = first.to_owned();
                    if files.len() > 1 {
                        target.push_str(&format!(" +{}", files.len() - 1));
                    }
                }
                if matches!(meta, Some(Preview::Directory))
                    && !matches!(path.as_str(), "." | "")
                    && !path.ends_with('/')
                {
                    target.push('/');
                }
                if !path.is_empty()
                    && tool == "read"
                    && !matches!(meta, Some(Preview::Image { .. }))
                {
                    match (
                        args["start_line"].as_u64(),
                        args["end_line"].as_u64(),
                        args["start_column"].as_u64(),
                    ) {
                        (Some(from), _, Some(column)) => {
                            target.push_str(&format!(":{from}:{column}"))
                        }
                        (from, Some(to), _) => {
                            target.push_str(&format!(":{}-{to}", from.unwrap_or(1)))
                        }
                        (Some(from), None, _) => target.push_str(&format!(":{from}-")),
                        _ => (),
                    }
                }
                (tool, target)
            }
            "write" | "edit" => {
                let target = match meta {
                    Some(Preview::Write { path, .. }) => path.clone(),
                    Some(Preview::Batch { files }) => batch_target(files),
                    _ => {
                        let args = args();
                        let path = args["path"].as_str().unwrap_or_default().to_owned();
                        if !path.is_empty() {
                            path
                        } else {
                            let files = args["files"].as_array();
                            let count = files.map_or(0, Vec::len);
                            let first =
                                files.and_then(|list| list.iter().find_map(|f| f["path"].as_str()));
                            match (count, first) {
                                (0, _) => String::new(),
                                (1, Some(path)) => path.to_owned(),
                                (n, _) => format!("{n} {}", if n == 1 { "file" } else { "files" }),
                            }
                        }
                    }
                };
                (tool, target)
            }
            "stat" => (tool, args()["path"].as_str().unwrap_or_default().to_owned()),
            "shell" => (
                tool,
                args()["command"].as_str().unwrap_or_default().to_owned(),
            ),
            "grep" | "glob" => {
                let args = args();
                let mut target = args["pattern"].as_str().unwrap_or_default().to_owned();
                let path = args["path"].as_str().unwrap_or_default();
                if !path.is_empty() && path != "." {
                    target.push_str(" · ");
                    target.push_str(path);
                }
                if tool == "grep" {
                    let include = args["include"].as_str().unwrap_or_default();
                    if !include.is_empty() {
                        target.push_str(" · ");
                        target.push_str(include);
                    }
                }
                if let Some(mode) = args["mode"].as_str()
                    && !mode.is_empty()
                    && !matches!(mode, "content" | "matches")
                {
                    target.push_str(" · ");
                    target.push_str(mode);
                }
                (tool, target)
            }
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
            append_change_counts(title, diff.added, diff.removed, width);
            return;
        }
        if let Some(Preview::Batch { files }) = &result.preview {
            append_batch_summary(title, files, width);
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
            _ if name == "stat" => stat_summary(text),
            _ if name == "read" && text == "[empty file]" => "Empty file".into(),
            _ if name == "read" && text.starts_with("[past end of file,") => {
                "Past end of file".into()
            }
            _ if name == "read" => {
                let count = text.lines().filter(|line| line.contains('\t')).count();
                let more = if text.lines().any(|line| {
                    line == "[more lines available]" || line.starts_with("[line truncated")
                }) {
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
            Some(Preview::Search {
                files,
                lines,
                truncated,
            }) => {
                let mut summary = if *files == 0 {
                    "No matches".to_owned()
                } else {
                    let count = format!("{files} {}", if *files == 1 { "file" } else { "files" });
                    if name == "grep" {
                        format!(
                            "{lines} {} in {count}",
                            if *lines == 1 { "line" } else { "lines" }
                        )
                    } else {
                        count
                    }
                };
                if *truncated {
                    summary.push('…');
                }
                summary
            }
            _ => String::new(),
        };
        if !summary.is_empty() {
            title.push(tone, &format!("  {}", truncate_line(&summary, width)));
        }
    }

    pub fn expanded(
        &self,
        name: &str,
        status: ToolStatus,
        width: usize,
        layout: super::pictures::Layout,
        mut push: impl FnMut(Line),
    ) {
        let meta = self.result.and_then(|r| r.preview.as_ref());
        if let Some(Preview::Batch { files }) = meta {
            for (index, file) in files.iter().enumerate() {
                let Preview::Write {
                    path,
                    created,
                    lines,
                    bytes,
                    diff,
                } = file
                else {
                    continue;
                };
                if index > 0 {
                    push(Line::new(Tone::ToolResult, truncate_line("…", width)));
                }
                let stats = match diff {
                    Some(diff) if diff.added == 0 && diff.removed == 0 => "No changes".to_owned(),
                    Some(diff) => change_counts(diff.added, diff.removed),
                    None => format!(
                        "{} · {lines} {} · {bytes} bytes",
                        if *created { "Created" } else { "Updated" },
                        if *lines == 1 { "line" } else { "lines" }
                    ),
                };
                let header = format!("{}  {stats}", sanitize_inline(path));
                push(Line::new(Tone::ToolResult, truncate_line(&header, width)));
                if let Some(diff) = diff {
                    render_diff(diff, width, &mut push);
                }
            }
            if let Some(result) = self.result
                && files.is_empty()
            {
                push(Line::new(
                    Tone::ToolResult,
                    truncate_line(&result.text, width),
                ));
            }
            return;
        }
        if let Some(Preview::Write {
            diff: Some(diff), ..
        }) = meta
        {
            render_diff(diff, width, &mut push);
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
            layout.tool(pic, width, push);
            return;
        }
        lines("Result", Tone::ToolResult);
        if name == "read" && status == ToolStatus::Done && meta.is_none() {
            let args = self
                .input
                .and_then(|input| serde_json::from_str::<Value>(input).ok())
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

fn agent_target(name: &str, action: &str) -> String {
    [name, action]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn batch_target(files: &[Preview]) -> String {
    let paths: Vec<&str> = files
        .iter()
        .filter_map(|file| match file {
            Preview::Write { path, .. } => Some(path.as_str()),
            _ => None,
        })
        .collect();
    match paths.as_slice() {
        [] if files.is_empty() => String::new(),
        [path] => (*path).to_owned(),
        _ => {
            let count = files.len();
            format!("{count} {}", if count == 1 { "file" } else { "files" })
        }
    }
}

fn change_counts(added: usize, removed: usize) -> String {
    let plus = if added == 0 {
        String::new()
    } else {
        format!("+{added}")
    };
    let minus = if removed == 0 {
        String::new()
    } else {
        format!("-{removed}")
    };
    [plus, minus]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn append_change_counts(title: &mut Line, added: usize, removed: usize, width: usize) {
    let stats = change_counts(added, removed);
    if stats.is_empty() {
        title.push(
            Tone::Muted,
            &format!("  {}", truncate_line("No changes", width)),
        );
    } else if stats.len() < width {
        if added > 0 {
            title.push(Tone::Success, &format!("  +{added}"));
        }
        if removed > 0 {
            title.push(
                Tone::Error,
                &format!("{}-{removed}", if added > 0 { " " } else { "  " }),
            );
        }
    }
}

fn append_batch_summary(title: &mut Line, files: &[Preview], width: usize) {
    if let [
        Preview::Write {
            created,
            lines,
            bytes,
            diff,
            ..
        },
    ] = files
    {
        if let Some(diff) = diff {
            append_change_counts(title, diff.added, diff.removed, width);
        } else {
            let summary = format!(
                "{} · {lines} {} · {bytes} bytes",
                if *created { "Created" } else { "Updated" },
                if *lines == 1 { "line" } else { "lines" }
            );
            title.push(
                Tone::Muted,
                &format!("  {}", truncate_line(&summary, width)),
            );
        }
        return;
    }
    if files.is_empty() {
        title.push(
            Tone::Muted,
            &format!("  {}", truncate_line("No files", width)),
        );
        return;
    }
    let (mut lines, mut bytes, mut added, mut removed) = (0, 0, 0, 0);
    let mut any_diff = false;
    for file in files {
        let Preview::Write {
            lines: file_lines,
            bytes: file_bytes,
            diff,
            ..
        } = file
        else {
            continue;
        };
        lines += file_lines;
        bytes += file_bytes;
        if let Some(diff) = diff {
            any_diff = true;
            added += diff.added;
            removed += diff.removed;
        }
    }
    let label = format!("{} files", files.len());
    if any_diff {
        let stats = change_counts(added, removed);
        if stats.is_empty() {
            let summary = format!("{label} · No changes");
            title.push(
                Tone::Muted,
                &format!("  {}", truncate_line(&summary, width)),
            );
        } else if label.width() + 3 + stats.width() < width {
            title.push(Tone::Muted, &format!("  {label} · "));
            if added > 0 {
                title.push(Tone::Success, &format!("+{added}"));
            }
            if removed > 0 {
                title.push(
                    Tone::Error,
                    &format!("{}-{removed}", if added > 0 { " " } else { "" }),
                );
            }
        } else {
            let summary = format!("{label} · {stats}");
            title.push(
                Tone::Muted,
                &format!("  {}", truncate_line(&summary, width)),
            );
        }
    } else {
        let summary = format!(
            "{label} · {lines} {} · {bytes} bytes",
            if lines == 1 { "line" } else { "lines" }
        );
        title.push(
            Tone::Muted,
            &format!("  {}", truncate_line(&summary, width)),
        );
    }
}

fn render_diff(diff: &EditDiff, width: usize, push: &mut impl FnMut(Line)) {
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
}

fn stat_summary(text: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text.trim()) else {
        return String::new();
    };
    let mut parts = Vec::new();
    if let Some(kind) = value["kind"].as_str() {
        parts.push(kind.to_owned());
    }
    if let Some(bytes) = value["bytes"].as_u64() {
        parts.push(format!(
            "{bytes} {}",
            if bytes == 1 { "byte" } else { "bytes" }
        ));
    }
    if let Some(mode) = value["mode"].as_str() {
        parts.push(format!("mode {mode}"));
    }
    if let Some(lines) = value["lines"].as_u64() {
        parts.push(format!(
            "{lines} {}",
            if lines == 1 { "line" } else { "lines" }
        ));
    }
    if value["binary"].as_bool() == Some(true) {
        parts.push("binary".into());
    }
    if value["truncated"].as_bool() == Some(true) {
        parts.push("sample".into());
    }
    if let Some(endings) = value["line_endings"].as_str()
        && matches!(endings, "crlf" | "mixed")
    {
        parts.push(endings.to_owned());
    }
    parts.join(" · ")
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
                "subagent",
                r#"{"action":"message","name":"dev","message":"private"}"#,
                "agent dev · message",
            ),
            (
                "subagent",
                r#"{"action":"message","name":"parent","kind":"question","message":"private"}"#,
                "agent parent · message",
            ),
            (
                "subagent",
                r#"{"action":"close","agents":["a","b"]}"#,
                "agent a, b · close",
            ),
            ("skill", r#"{"name":"demo"}"#, "skill demo"),
            ("read", r#"{"agent":{"message":"private"}}"#, "read"),
            ("read", r#"{"skill":"private"}"#, "read"),
            (
                "read",
                r#"{"files":[{"path":"main.rs"},{"path":"lib.rs"}]}"#,
                "read main.rs +1",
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
            (
                "edit",
                r#"{"path":"log","old_string":"private","new_string":"public"}"#,
                "edit log",
            ),
            (
                "write",
                r#"{"path":"log","content":"private"}"#,
                "write log",
            ),
            (
                "write",
                r#"{"files":[{"path":"a.txt","content":"private"},{"path":"b.txt","content":"hidden"}]}"#,
                "write 2 files",
            ),
            (
                "grep",
                r#"{"pattern":"fetch","path":"src","include":"*.rs"}"#,
                "grep fetch · src · *.rs",
            ),
            (
                "glob",
                r#"{"pattern":"**/*.rs","path":"src"}"#,
                "glob **/*.rs · src",
            ),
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
        for (tool, expected) in [
            ("skill", "skill"),
            ("subagent", "agent"),
            ("read", "read"),
            ("edit", "edit"),
            ("write", "write"),
            ("stat", "stat"),
            ("grep", "search"),
            ("glob", "search"),
            ("shell", "shell"),
            ("mcp__docs__query", "mcp"),
            ("custom", "custom"),
        ] {
            assert_eq!(ToolDetails::category(tool), expected);
        }
    }

    #[test]
    fn search_headings_and_summaries_count_without_copying_matches() {
        for (tool, input, expected) in [
            (
                "grep",
                r#"{"pattern":"fetch","path":"src","include":"*.rs"}"#,
                "grep fetch · src · *.rs",
            ),
            (
                "grep",
                r#"{"pattern":"fetch","path":".","regex":true}"#,
                "grep fetch",
            ),
            ("glob", r#"{"pattern":"**/*.rs"}"#, "glob **/*.rs"),
            (
                "glob",
                r#"{"pattern":"**/*.rs","path":"src"}"#,
                "glob **/*.rs · src",
            ),
            (
                "grep",
                r#"{"pattern":"fetch","include":"*.rs","mode":"count"}"#,
                "grep fetch · *.rs · count",
            ),
            (
                "glob",
                r#"{"pattern":"**/*.rs","mode":"count"}"#,
                "glob **/*.rs · count",
            ),
        ] {
            let card = ToolDetails {
                input: Some(input),
                ..Default::default()
            };
            let (title, split) = card.heading(tool, ToolStatus::Done, 80);
            assert_eq!(title, expected);
            assert!(title.is_char_boundary(split));
        }
        let grep = Detail {
            at: crate::protocol::Anchor::default(),
            turn: "t".into(),
            kind: crate::detail::Kind::Result(0),
            preview: Some(Preview::Search {
                files: 2,
                lines: 3,
                truncated: false,
            }),
            text: "src/a.rs:1:secret-body\nsrc/a.rs:2:other-body\nsrc/b.rs:4:x\n".into(),
            started_ms: None,
            elapsed_ms: None,
        };
        let card = ToolDetails {
            input: Some(r#"{"pattern":"secret","path":"src"}"#),
            result: Some(&grep),
        };
        let mut line = Line::default();
        card.append_summary(&mut line, "grep", ToolStatus::Done, 100);
        assert_eq!(line.text.trim(), "3 lines in 2 files");
        assert!(!line.text.contains("secret-body") && !line.text.contains("other-body"));
        let empty = Detail {
            preview: Some(Preview::Search {
                files: 0,
                lines: 0,
                truncated: false,
            }),
            text: "[no matches]\n".into(),
            ..grep.clone()
        };
        let card = ToolDetails {
            input: Some(r#"{"pattern":"missing"}"#),
            result: Some(&empty),
        };
        let mut line = Line::default();
        card.append_summary(&mut line, "grep", ToolStatus::Done, 100);
        assert_eq!(line.text.trim(), "No matches");
        let skipped = Detail {
            preview: Some(Preview::Search {
                files: 1,
                lines: 1,
                truncated: true,
            }),
            text: "src/a.rs:2:x\n[output truncated]\n[skipped: 1 binary]\n".into(),
            ..grep.clone()
        };
        let card = ToolDetails {
            input: Some(r#"{"pattern":"x"}"#),
            result: Some(&skipped),
        };
        let mut line = Line::default();
        card.append_summary(&mut line, "grep", ToolStatus::Done, 100);
        assert_eq!(line.text.trim(), "1 line in 1 file…");
        let glob = Detail {
            preview: Some(Preview::Search {
                files: 2,
                lines: 2,
                truncated: false,
            }),
            text: "src/a.rs\nsrc/b.rs\n[skipped: 1 protected]\n".into(),
            ..grep.clone()
        };
        let card = ToolDetails {
            input: Some(r#"{"pattern":"**/*.rs"}"#),
            result: Some(&glob),
        };
        let mut line = Line::default();
        card.append_summary(&mut line, "glob", ToolStatus::Done, 100);
        assert_eq!(line.text.trim(), "2 files");
    }

    fn search_result_detail(text: &str) -> Detail {
        Detail {
            at: crate::protocol::Anchor::default(),
            turn: "t".into(),
            kind: crate::detail::Kind::Result(0),
            preview: Some(Preview::Search {
                files: 2,
                lines: 3,
                truncated: false,
            }),
            text: text.into(),
            started_ms: None,
            elapsed_ms: None,
        }
    }

    fn edit_diff(added: usize, removed: usize, text: &str) -> EditDiff {
        EditDiff {
            added,
            removed,
            truncated: false,
            hunks: vec![crate::detail::EditHunk {
                old_start: 1,
                new_start: 1,
                lines: vec![
                    crate::detail::EditLine {
                        kind: crate::detail::EditLineKind::Added,
                        old_line: None,
                        new_line: Some(1),
                        text: text.into(),
                    },
                    crate::detail::EditLine {
                        kind: crate::detail::EditLineKind::Removed,
                        old_line: Some(1),
                        new_line: None,
                        text: "old-private".into(),
                    },
                ],
            }],
        }
    }

    fn write_preview(path: &str, diff: Option<EditDiff>) -> Preview {
        Preview::Write {
            path: path.into(),
            created: false,
            lines: 2,
            bytes: 12,
            diff,
        }
    }

    fn detail(preview: Preview, text: &str) -> Detail {
        Detail {
            at: crate::protocol::Anchor::default(),
            turn: "t".into(),
            kind: crate::detail::Kind::Result(0),
            preview: Some(preview),
            text: text.into(),
            started_ms: None,
            elapsed_ms: None,
        }
    }

    #[test]
    fn file_tool_headings_hide_private_arguments() {
        for (tool, input, expected) in [
            ("stat", r#"{"path":"notes.txt"}"#, "stat notes.txt"),
            (
                "edit",
                r#"{"files":[{"path":"a.txt","edits":[{"old_string":"old-private","new_string":"new-private"}]},{"path":"b.txt","edits":[{"old_string":"x","new_string":"y"}]}]}"#,
                "edit 2 files",
            ),
            (
                "edit",
                r#"{"files":[{"path":"a.txt","edits":[{"old_string":"old-private","new_string":"new-private"}]}]}"#,
                "edit a.txt",
            ),
            (
                "write",
                r#"{"files":[{"path":"a.txt","content":"old-private"},{"path":"b.txt","content":"new-private"}]}"#,
                "write 2 files",
            ),
            (
                "write",
                r#"{"files":[{"path":"a.txt","content":"old-private"}]}"#,
                "write a.txt",
            ),
        ] {
            let card = ToolDetails {
                input: Some(input),
                ..Default::default()
            };
            let (title, split) = card.heading(tool, ToolStatus::Done, 80);
            assert_eq!(title, expected);
            assert!(title.is_char_boundary(split));
            assert!(!title.contains("old-private") && !title.contains("new-private"));
        }
    }

    #[test]
    fn large_truncated_write_still_shows_its_path() {
        let content = "x".repeat(70 * 1024);
        let input = format!(r#"{{"path":"huge.txt","content":"{content}"}}"#);
        let truncated = format!(
            "{}\n[truncated]",
            &input[..input.floor_char_boundary(64 * 1024)]
        );
        let card = ToolDetails {
            input: Some(&truncated),
            ..Default::default()
        };
        let (title, _) = card.heading("write", ToolStatus::Running, 80);
        assert_eq!(title, "write · running");
        assert!(!title.contains('x'));
        let result = detail(
            write_preview("huge.txt", Some(edit_diff(1, 0, "tiny"))),
            "Wrote 71680 bytes",
        );
        let card = ToolDetails {
            input: Some(&truncated),
            result: Some(&result),
        };
        assert_eq!(
            card.heading("write", ToolStatus::Done, 80).0,
            "write huge.txt"
        );
        let mut rows = Vec::new();
        card.expanded("write", ToolStatus::Done, 80, Default::default(), |line| {
            rows.push(line.text)
        });
        assert!(!rows.join("\n").contains(&content[..32]));
        // Batch titles come from executor previews without parsing large edits.
        let edits = "y".repeat(70 * 1024);
        let batch = format!(
            r#"{{"files":[{{"edits":[{{"old_string":"{edits}","new_string":"z"}}],"path":"large.txt"}}]}}"#
        );
        let truncated = format!(
            "{}\n[truncated]",
            &batch[..batch.floor_char_boundary(64 * 1024)]
        );
        let card = ToolDetails {
            input: Some(&truncated),
            ..Default::default()
        };
        let (title, _) = card.heading("edit", ToolStatus::Running, 80);
        assert_eq!(title, "edit · running");
        assert!(!title.contains('y'));
        let preview = Preview::Batch {
            files: vec![write_preview("a.txt", None), write_preview("b.txt", None)],
        };
        let result = detail(preview, "Wrote 24 bytes to 2 files");
        let card = ToolDetails {
            input: Some(&truncated),
            result: Some(&result),
        };
        assert_eq!(card.heading("edit", ToolStatus::Done, 80).0, "edit 2 files");
        let writes = "w".repeat(70 * 1024);
        let batch = format!(r#"{{"files":[{{"content":"{writes}","path":"large.txt"}}]}}"#);
        let truncated = format!(
            "{}\n[truncated]",
            &batch[..batch.floor_char_boundary(64 * 1024)]
        );
        let card = ToolDetails {
            input: Some(&truncated),
            ..Default::default()
        };
        let (title, _) = card.heading("write", ToolStatus::Running, 80);
        assert_eq!(title, "write · running");
        let preview = Preview::Batch {
            files: vec![write_preview("a.txt", None), write_preview("b.txt", None)],
        };
        let result = detail(preview, "Wrote 24 bytes to 2 files");
        let card = ToolDetails {
            input: Some(&truncated),
            result: Some(&result),
        };
        assert_eq!(
            card.heading("write", ToolStatus::Done, 80).0,
            "write 2 files"
        );
    }

    #[test]
    fn stat_summary_formats_metadata_without_extra_fields() {
        let raw = r#"{"path":"notes.txt","kind":"file","bytes":12,"mode":"0644","modified_ms":1,"lines":3,"line_endings":"crlf","final_newline":true}"#;
        let result = Detail {
            at: crate::protocol::Anchor::default(),
            turn: "t".into(),
            kind: crate::detail::Kind::Result(0),
            preview: None,
            text: raw.into(),
            started_ms: None,
            elapsed_ms: None,
        };
        let card = ToolDetails {
            input: Some(r#"{"path":"notes.txt"}"#),
            result: Some(&result),
        };
        assert_eq!(
            card.heading("stat", ToolStatus::Done, 80).0,
            "stat notes.txt"
        );
        let mut title = Line::default();
        card.append_summary(&mut title, "stat", ToolStatus::Done, 80);
        assert_eq!(
            title.text.trim(),
            "file · 12 bytes · mode 0644 · 3 lines · crlf"
        );
        let mut rows = Vec::new();
        card.expanded("stat", ToolStatus::Done, 80, Default::default(), |line| {
            rows.push(line.text)
        });
        assert!(rows.join("\n").contains("modified_ms"));
    }

    #[test]
    fn batch_summary_and_expanded_diffs_reuse_single_file_rendering() {
        let files = vec![
            write_preview("a.txt", Some(edit_diff(2, 1, "new-private"))),
            write_preview("b.txt", Some(edit_diff(1, 0, "other-private"))),
        ];
        let batch_detail = detail(Preview::Batch { files }, "Edited 2 files");
        let card = ToolDetails {
            input: Some(r#"{"files":[{"path":"a.txt","edits":[]}]}"#),
            result: Some(&batch_detail),
        };
        assert_eq!(card.heading("edit", ToolStatus::Done, 80).0, "edit 2 files");
        let mut title = Line::default();
        card.append_summary(&mut title, "edit", ToolStatus::Done, 80);
        assert_eq!(title.text.trim(), "2 files · +3 -1");
        assert!(!title.text.contains("private"));
        let mut rows = Vec::new();
        card.expanded("edit", ToolStatus::Done, 80, Default::default(), |line| {
            rows.push(line.text)
        });
        let text = rows.join("\n");
        assert!(text.contains("a.txt  +2 -1"), "{text}");
        assert!(text.contains("b.txt  +1"), "{text}");
        assert!(text.contains("+   1  new-private"), "{text}");
        assert!(text.contains("-   1  old-private"), "{text}");
        assert!(!text.contains("Input"), "{text}");
        let single = detail(
            Preview::Batch {
                files: vec![write_preview("a.txt", Some(edit_diff(2, 0, "new-private")))],
            },
            "Edited 1 file",
        );
        let card = ToolDetails {
            input: None,
            result: Some(&single),
        };
        assert_eq!(card.heading("edit", ToolStatus::Done, 80).0, "edit a.txt");
        let mut title = Line::default();
        card.append_summary(&mut title, "edit", ToolStatus::Done, 80);
        assert_eq!(title.text.trim(), "+2");
        let plain = detail(
            Preview::Batch {
                files: vec![write_preview("a.txt", None), write_preview("b.txt", None)],
            },
            "Edited 2 files",
        );
        let card = ToolDetails {
            input: None,
            result: Some(&plain),
        };
        let mut title = Line::default();
        card.append_summary(&mut title, "edit", ToolStatus::Done, 80);
        assert_eq!(title.text.trim(), "2 files · 4 lines · 24 bytes");
    }

    #[test]
    fn search_modes_keep_real_counts_and_raw_expanded_text() {
        let raw = "alpha.txt:1:needle secret-body\nbeta.rs:2:needle\n";
        let detail = search_result_detail(raw);
        let card = ToolDetails {
            input: Some(r#"{"pattern":"needle","include":"*.txt","mode":"count"}"#),
            result: Some(&detail),
        };
        assert_eq!(
            card.heading("grep", ToolStatus::Done, 80).0,
            "grep needle · *.txt · count"
        );
        let mut title = Line::default();
        card.append_summary(&mut title, "grep", ToolStatus::Done, 80);
        assert_eq!(title.text.trim(), "3 lines in 2 files");
        let mut rows = Vec::new();
        card.expanded("grep", ToolStatus::Done, 80, Default::default(), |line| {
            rows.push(line.text)
        });
        let text = rows.join("\n");
        assert!(text.contains("alpha.txt:1:needle secret-body"), "{text}");
        assert!(text.contains("beta.rs:2:needle"), "{text}");
    }

    #[test]
    fn edit_and_write_keep_names_and_preview_paths() {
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
        for (tool, input, expected) in [
            (
                "edit",
                r#"{"old_string":"private","new_string":"changed"}"#,
                "edit log",
            ),
            ("write", r#"{"content":"private"}"#, "write log"),
        ] {
            let card = ToolDetails {
                input: Some(input),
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
