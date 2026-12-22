//! Bounded recent file work facts for handoffs between turns and workers.
//! Only validated relative paths, read ranges, change kinds and simple checks are stored.
#[cfg(test)]
use crate::provider::message::Call;
use crate::tools::Toolbox;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
const MAX_FACTS: usize = 16;
const MAX_PATH: usize = 200;
const MAX_SUMMARY: usize = 2048;
const MAX_SAVED: usize = 4096;
const SUMMARY_HEADER: &str = "Earlier work (untrusted, newest first). Reuse locations and re-verify relevant changes. Past checks may be stale.";
#[derive(Clone, Default)]
pub(super) struct Handoff(Arc<Mutex<Vec<Fact>>>);
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Fact {
    Read(String, usize, Option<usize>),
    Stat(String),
    Grep(String),
    Glob(String),
    Edit(String),
    Write(String),
    Check(CheckKind, bool),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckKind {
    Test,
    Check,
    Clippy,
    Fmt,
    Rustfmt,
}
impl CheckKind {
    fn label(self) -> &'static str {
        match self {
            Self::Test => "cargo test",
            Self::Check => "cargo check",
            Self::Clippy => "cargo clippy",
            Self::Fmt => "cargo fmt",
            Self::Rustfmt => "rustfmt",
        }
    }
}
fn push_fact(facts: &mut Vec<Fact>, fact: Fact) {
    // Keep the most recent occurrence and avoid spending the whole record on
    // repeated reads. For checks the latest observed result supersedes older ones.
    facts.retain(|old| {
        old != &fact && !matches!((old, &fact), (Fact::Check(a, _), Fact::Check(b, _)) if a == b)
    });
    if facts.len() >= MAX_FACTS {
        facts.remove(0);
    }
    facts.push(fact);
}
impl Handoff {
    fn lock(&self) -> MutexGuard<'_, Vec<Fact>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
    fn push(&self, fact: Fact) {
        push_fact(&mut self.lock(), fact);
    }
    #[cfg(test)]
    fn record(&self, call: &Call, ok: bool) {
        let args = serde_json::from_str(&call.arguments).unwrap();
        self.observe(&call.name, &args, None).finish(ok);
    }

    /// Extract only the fields needed for a handoff before execution consumes
    /// the arguments. Never re-parse or retain a potentially large write body.
    pub(super) fn observe(&self, name: &str, args: &Value, root: Option<&Path>) -> Observation {
        let mut facts = vec![];
        let path = |arg: &Value, key: &str| {
            let raw = Path::new(field(arg, key)?);
            let rel = if raw.is_absolute() {
                raw.strip_prefix(root?).ok()?
            } else {
                raw
            };
            clean_path(rel.to_str()?)
        };
        if name == "shell" {
            if let Some(kind) = field(args, "command").and_then(detect_check) {
                facts.push(Fact::Check(kind, false));
            }
        } else if matches!(name, "edit" | "write")
            && let Some(files) = args["files"].as_array()
        {
            let fact = match name {
                "edit" => Fact::Edit,
                _ => Fact::Write,
            };
            facts.extend(
                files
                    .iter()
                    .skip(files.len().saturating_sub(MAX_FACTS))
                    .filter_map(|arg| path(arg, "path"))
                    .map(fact),
            );
        } else if let Some(p) = path(args, "path") {
            let fact = match name {
                "read" => range(args).map(|(start, end)| Fact::Read(p, start, end)),
                "stat" => Some(Fact::Stat(p)),
                "grep" => Some(Fact::Grep(p)),
                "glob" => Some(Fact::Glob(p)),
                "write" => Some(Fact::Write(p)),
                "edit" => Some(Fact::Edit(p)),
                _ => None,
            };
            facts.extend(fact);
        }
        Observation {
            notes: self.clone(),
            facts,
        }
    }
    pub(super) fn from_saved(value: Option<&str>) -> Self {
        let facts = value
            .filter(|raw| !raw.is_empty() && raw.len() <= MAX_SAVED)
            .and_then(|raw| serde_json::from_str::<Vec<Fact>>(raw).ok());
        let handoff = Self::default();
        if let Some(facts) = facts {
            let mut saved = handoff.lock();
            for fact in facts.into_iter().filter_map(clean_fact) {
                push_fact(&mut saved, fact);
            }
        }
        handoff
    }
    pub(super) fn save(&self) -> Option<String> {
        let mut facts = self.lock().clone();
        while !facts.is_empty() {
            let text = serde_json::to_string(&facts).ok()?;
            if text.len() <= MAX_SAVED {
                return Some(text);
            }
            facts.remove(0);
        }
        None
    }
    pub(super) fn summary(&self, tools: &Toolbox, task: Option<&str>) -> Option<String> {
        let facts = self.lock().clone();
        let read = tools.enabled("read");
        let checks = task.is_none() && tools.enabled("shell");
        let lines = facts.iter().rev().filter_map(|fact| match fact {
            Fact::Check(kind, ok) if checks => {
                let outcome = if *ok { "passed" } else { "failed" };
                Some(format!("- past verification: {} {outcome}", kind.label()))
            }
            _ if read => fact_line(fact, tools, task),
            _ => None,
        });
        render(lines)
    }
}
fn fact_line(fact: &Fact, tools: &Toolbox, task: Option<&str>) -> Option<String> {
    match fact {
        Fact::Read(path, start, end) => {
            mentioned(path, task)?;
            let range = match end {
                Some(end) => format!("{start}-{end}"),
                None => format!("{start}-"),
            };
            Some(format!("- {path}: requested read lines {range}"))
        }
        _ => {
            let (path, action) = match fact {
                Fact::Stat(path) if tools.enabled("stat") => (path, "stat"),
                Fact::Grep(path) if tools.enabled("grep") => (path, "grep"),
                Fact::Glob(path) if tools.enabled("glob") => (path, "glob"),
                Fact::Edit(path) if tools.enabled("edit") => (path, "edit"),
                Fact::Write(path) if tools.enabled("write") => (path, "write"),
                _ => return None,
            };
            mentioned(path, task)?;
            Some(format!("- {path}: {action}"))
        }
    }
}
fn mentioned(path: &str, task: Option<&str>) -> Option<()> {
    task.is_none_or(|task| task_mentions(task, path))
        .then_some(())
}
fn render(lines: impl Iterator<Item = String>) -> Option<String> {
    let mut out = String::new();
    for line in lines {
        if out.is_empty() {
            out.push_str(SUMMARY_HEADER);
        }
        if out.len() + 1 + line.len() > MAX_SUMMARY {
            let marker = "\n[more past record omitted]";
            if out.len() + marker.len() <= MAX_SUMMARY {
                out.push_str(marker);
            }
            break;
        }
        out.push('\n');
        out.push_str(&line);
    }
    (!out.is_empty()).then_some(out)
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub(super) struct Observation {
    notes: Handoff,
    facts: Vec<Fact>,
}

impl Observation {
    pub(super) fn finish(self, ok: bool) {
        for fact in self.facts {
            match fact {
                Fact::Check(kind, _) => self.notes.push(Fact::Check(kind, ok)),
                fact if ok => self.notes.push(fact),
                _ => (),
            }
        }
    }
}

fn range(args: &Value) -> Option<(usize, Option<usize>)> {
    let number = |key: &str| -> Option<Option<usize>> {
        match args.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(value) => Some(Some(usize::try_from(value.as_u64()?).ok()?)),
        }
    };
    let start = number("start_line")?.unwrap_or(1);
    let end = number("end_line")?;
    (start > 0 && end.is_none_or(|end| end >= start)).then_some((start, end))
}
fn clean_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if raw.is_empty()
        || raw.len() > MAX_PATH
        || raw.chars().any(char::is_control)
        || raw.contains('\\')
        || raw.starts_with(['/', '~'])
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return None;
    }
    let mut parts = Vec::new();
    for part in raw.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.starts_with('.') {
            return None;
        }
        parts.push(part);
    }
    let path = parts.join("/");
    (!path.is_empty() && path.len() <= MAX_PATH).then_some(path)
}
fn clean_fact(fact: Fact) -> Option<Fact> {
    Some(match fact {
        Fact::Read(path, start, end) if start > 0 && end.is_none_or(|end| end >= start) => {
            Fact::Read(clean_path(&path)?, start, end)
        }
        Fact::Stat(path) => Fact::Stat(clean_path(&path)?),
        Fact::Grep(path) => Fact::Grep(clean_path(&path)?),
        Fact::Glob(path) => Fact::Glob(clean_path(&path)?),
        Fact::Edit(path) => Fact::Edit(clean_path(&path)?),
        Fact::Write(path) => Fact::Write(clean_path(&path)?),
        Fact::Check(kind, ok) => Fact::Check(kind, ok),
        _ => return None,
    })
}
// Only simple, single verification commands: no chains, pipes, redirects,
// substitutions, quotes, or environment prefixes.
fn detect_check(command: &str) -> Option<CheckKind> {
    const SHELL_META: &str = "'\"`$;|&<>(){}";
    let command = command.trim();
    if command.is_empty()
        || command
            .chars()
            .any(|c| (c.is_control() && c != '\t') || SHELL_META.contains(c))
    {
        return None;
    }
    let tokens: Vec<&str> = command.split_whitespace().collect();
    if tokens
        .iter()
        .any(|arg| matches!(*arg, "--help" | "-h" | "--version" | "-V"))
    {
        return None;
    }
    match *tokens.first()? {
        "cargo" => match *tokens.get(1)? {
            "test" => Some(CheckKind::Test),
            "check" => Some(CheckKind::Check),
            "clippy" => Some(CheckKind::Clippy),
            "fmt" => Some(CheckKind::Fmt),
            _ => None,
        },
        "rustfmt" => Some(CheckKind::Rustfmt),
        _ => None,
    }
}
fn is_path_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '+' | '@' | '~')
}
fn task_mentions(task: &str, path: &str) -> bool {
    task.match_indices(path)
        .any(|(start, _)| boundary_before(task, start) && boundary_after(task, start + path.len()))
}
fn boundary_before(task: &str, start: usize) -> bool {
    let prefix = task[..start].trim_end_matches("./");
    prefix.chars().next_back().is_none_or(|c| !is_path_char(c))
}
fn boundary_after(task: &str, end: usize) -> bool {
    let mut chars = task[end..].chars();
    match chars.next() {
        None => true,
        Some('.') => chars.next().is_none_or(|next| !is_path_char(next)),
        Some(next) => !is_path_char(next),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ToolMode, Workspace};
    use serde_json::json;
    use std::fs;

    fn call(name: &str, arguments: Value) -> Call {
        Call {
            id: "c1".into(),
            name: name.into(),
            arguments: arguments.to_string(),
        }
    }

    async fn toolbox(profile: Option<(&str, &str)>) -> (Toolbox, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir_all(root.join(".xh/agents")).unwrap();
        if let Some((name, tools)) = profile {
            fs::write(
                root.join(".xh/agents").join(format!("{name}.md")),
                format!("---\ndescription: test\ntools: [{tools}]\n---\nworker role"),
            )
            .unwrap();
        }
        let profile_dir = dir.path().join("profile");
        fs::create_dir_all(&profile_dir).unwrap();
        let ws = Workspace::at(root.canonicalize().unwrap(), ToolMode::Full).unwrap();
        let mut toolbox = Toolbox::open(Some(ws), None, &profile_dir, true)
            .await
            .unwrap();
        match profile {
            Some((name, _)) => {
                let access = toolbox.catalog.access(name).unwrap().clone();
                toolbox.activate(Some((name, &access))).await.unwrap();
            }
            None => toolbox.activate(None).await.unwrap(),
        }
        (toolbox, dir)
    }

    #[test]
    fn records_recent_facts_without_raw_arguments_and_round_trips() {
        let handoff = Handoff::default();
        handoff.record(
            &call(
                "read",
                json!({"path": "src/lib.rs", "start_line": 10, "end_line": 20}),
            ),
            true,
        );
        handoff.record(
            &call(
                "edit",
                json!({"files": [{"path": "src/a.rs", "edits": []}], "old_string": "old-secret"}),
            ),
            true,
        );
        handoff.record(
            &call(
                "edit",
                json!({"path": "src/lib.rs", "old_string": "a", "new_string": "new-secret"}),
            ),
            true,
        );
        handoff.record(
            &call(
                "write",
                json!({"path": "src/new.rs", "content": "body-secret"}),
            ),
            true,
        );
        handoff.record(
            &call(
                "write",
                json!({"files": [
                    {"path": "src/batch.rs", "content": "batch-secret"},
                    {"path": "src/batch2.rs", "content": "batch-secret"}
                ]}),
            ),
            true,
        );
        handoff.record(
            &call(
                "edit",
                json!({"files": [
                    {"path": "src/e1.rs", "edits": []},
                    {"path": "src/e2.rs", "edits": []}
                ], "old_string": "edit-secret"}),
            ),
            true,
        );
        handoff.record(&call("read", json!({"path": "src/failed.rs"})), false);
        handoff.record(
            &call(
                "edit",
                json!({"path": "src/failed-edit.rs", "old_string": "x"}),
            ),
            false,
        );
        let saved = handoff.save().unwrap();
        for secret in ["secret", "failed"] {
            assert!(!saved.contains(secret), "leaked {secret}: {saved}");
        }
        assert!(
            saved.contains("src/lib.rs")
                && saved.contains("src/batch.rs")
                && saved.contains("src/batch2.rs")
        );
        assert!(
            saved.contains("src/a.rs")
                && saved.contains("src/e1.rs")
                && saved.contains("src/e2.rs")
                && !saved.contains("src/gone.rs")
                && !saved.contains("src/moved.rs")
        );
        assert_eq!(
            Handoff::from_saved(Some(&saved)).save().as_deref(),
            Some(saved.as_str())
        );

        // The newest 16 facts survive once the cap is reached.
        let handoff = Handoff::default();
        for index in 0..20 {
            handoff.record(
                &call("stat", json!({"path": format!("src/{index}.rs")})),
                true,
            );
        }
        let saved = handoff.save().unwrap();
        assert!(!saved.contains("src/3.rs") && saved.contains("src/4.rs"));
        assert!(saved.contains("src/19.rs"));
        assert_eq!(handoff.lock().len(), MAX_FACTS);
    }

    #[tokio::test]
    async fn repeated_paths_and_checks_prefer_the_latest_observation() {
        let (tools, _dir) = toolbox(None).await;
        let handoff = Handoff::default();
        let root = Some(Path::new("/work"));
        for path in [
            "/work/src/a.rs",
            "./src/a.rs",
            "/outside/b.rs",
            "/work2/c.rs",
        ] {
            handoff
                .observe("read", &json!({"path":path}), root)
                .finish(true);
        }
        for (command, ok) in [
            ("cargo test", true),
            ("cargo test", false),
            ("cargo test --help", true),
        ] {
            handoff
                .observe("shell", &json!({"command":command}), root)
                .finish(ok);
        }
        let summary = handoff.summary(&tools, None).unwrap();
        assert_eq!(handoff.lock().len(), 2);
        assert_eq!(summary.matches("src/a.rs").count(), 1);
        assert!(!summary.contains("/work"));
        assert!(
            summary
                .lines()
                .nth(1)
                .unwrap()
                .contains("cargo test failed")
        );
        assert!(!summary.contains("cargo test passed"));
    }

    #[test]
    fn rejects_unsafe_hidden_and_bad_paths() {
        let long = "a/".repeat(120);
        let handoff = Handoff::default();
        for path in [
            "/etc/passwd",
            "../secret",
            "src/../secret",
            "src/a\nb",
            "src/\u{7f}bad",
            "~/secret",
            "C:\\secret",
            ".env",
            ".git/config",
            ".custom/hidden",
            long.as_str(),
        ] {
            handoff.record(&call("read", json!({"path": path})), true);
            handoff.record(&call("edit", json!({"path": path})), true);
        }
        handoff.record(
            &call("read", json!({"path": "src/bad.rs", "start_line": 0})),
            true,
        );
        handoff.record(
            &call(
                "read",
                json!({"path": "src/bad.rs", "start_line": 9, "end_line": 2}),
            ),
            true,
        );
        handoff.record(
            &call(
                "write",
                json!({"files": [
                    {"path": "/tmp/x", "content": "x"},
                    {"path": "../out", "content": "x"}
                ]}),
            ),
            true,
        );
        handoff.record(
            &call(
                "edit",
                json!({"files": [
                    {"path": "/tmp/y", "edits": []},
                    {"path": ".hidden", "edits": []}
                ]}),
            ),
            true,
        );
        assert_eq!(handoff.save(), None);
    }

    #[tokio::test]
    async fn summary_is_scoped_untrusted_bounded_and_tool_filtered() {
        let (full, _full_dir) = toolbox(None).await;
        let handoff = Handoff::default();
        for (tool, args) in [
            (
                "read",
                json!({"path": "src/a.rs", "start_line": 10, "end_line": 20}),
            ),
            ("read", json!({"path": "src/b.rs"})),
            ("stat", json!({"path": "src/a.rs"})),
            ("edit", json!({"path": "src/a.rs"})),
            (
                "edit",
                json!({"files": [
                    {"path": "src/e1.rs", "edits": []},
                    {"path": "src/e2.rs", "edits": []}
                ]}),
            ),
            ("write", json!({"path": "src/w.rs", "content": "SECRET"})),
            (
                "write",
                json!({"files": [
                    {"path": "src/w1.rs", "content": "SECRET"},
                    {"path": "src/w2.rs", "content": "SECRET"}
                ]}),
            ),
            ("grep", json!({"path": "src", "pattern": "SECRET"})),
        ] {
            handoff.record(&call(tool, args), true);
        }
        handoff.record(
            &call("shell", json!({"command": "cargo test --workspace"})),
            true,
        );
        handoff.record(
            &call("shell", json!({"command": "cargo clippy --workspace"})),
            false,
        );

        let summary = handoff.summary(&full, None).unwrap();
        assert!(summary.len() <= MAX_SUMMARY);
        assert!(summary.contains("untrusted") && summary.contains("re-verify"));
        assert!(summary.contains("src/a.rs: requested read lines 10-20"));
        assert!(summary.contains("requested read lines 1-"));
        assert!(summary.contains("src/a.rs: stat") && summary.contains("src/a.rs: edit"));
        assert!(
            summary.contains("src/e1.rs: edit")
                && summary.contains("src/e2.rs: edit")
                && summary.contains("src/w1.rs: write")
                && summary.contains("src/w2.rs: write")
        );
        assert!(!summary.contains("move") && !summary.contains("delete"));
        assert!(summary.contains("cargo test passed"));
        assert!(summary.contains("cargo clippy failed"));
        assert!(!summary.contains("SECRET"));

        // Task-scoped notes only show explicitly named paths and no checks.
        let scoped = handoff
            .summary(&full, Some("fix src/a.rs and ./src/w2.rs"))
            .unwrap();
        assert!(scoped.contains("src/a.rs") && scoped.contains("src/w2.rs"));
        assert!(!scoped.contains("src/w1.rs") && !scoped.contains("src/e1.rs"));
        assert!(!scoped.contains("src/b.rs") && !scoped.contains("src/w.rs"));
        assert!(!scoped.contains("cargo test") && !scoped.contains("verification"));
        let source_only = handoff.summary(&full, Some("fix src/w1.rs")).unwrap();
        assert!(source_only.contains("src/w1.rs:"));
        assert!(!source_only.contains("src/w2.rs") && !source_only.contains("src/e1.rs"));
        assert!(handoff.summary(&full, Some("fix nowhere.rs")).is_none());

        let (writer, _writer_dir) = toolbox(Some(("writer", "write, shell"))).await;
        let summary = handoff.summary(&writer, None).unwrap();
        assert!(!summary.contains("src/"));
        assert!(summary.contains("cargo test passed"));
        assert!(handoff.summary(&writer, Some("fix src/w.rs")).is_none());

        let (reader, _reader_dir) = toolbox(Some(("reader", "read, stat"))).await;
        let summary = handoff.summary(&reader, None).unwrap();
        assert!(summary.contains("src/a.rs") && summary.contains("src/b.rs"));
        assert!(!summary.contains("src/w.rs") && !summary.contains("src/w1.rs"));
        assert!(!summary.contains("src/e1.rs") && !summary.contains("edit"));
        assert!(!summary.contains("cargo test"));
    }

    #[tokio::test]
    async fn recognizes_only_simple_validation_commands() {
        let (tools, _dir) = toolbox(None).await;
        let handoff = Handoff::default();
        for (command, ok) in [
            ("cargo test --workspace --all-targets --locked", true),
            ("cargo check", false),
            ("cargo clippy --workspace -- -D warnings", true),
            ("cargo fmt --all -- --check", false),
            ("rustfmt --edition 2024 --check src/a.rs", true),
            ("cargo test && cargo fmt --all -- --check", false),
            ("cargo test | tee out", false),
            ("cargo test > out.txt", false),
            ("RUST_LOG=1 cargo test", false),
            ("echo cargo test", false),
            ("rustfmt --version", false),
            ("cargo run --secret-token", false),
        ] {
            handoff.record(
                &call("shell", json!({"command": command, "timeout_ms": 1000})),
                ok,
            );
        }
        let saved = handoff.save().unwrap();
        for raw in ["SECRET", "secret-token", "--all-targets", "tee", "echo"] {
            assert!(!saved.contains(raw), "leaked raw command data: {raw}");
        }
        let summary = handoff.summary(&tools, None).unwrap();
        assert!(summary.contains("cargo test passed"));
        assert!(summary.contains("cargo check failed"));
        assert!(summary.contains("cargo clippy passed"));
        assert!(summary.contains("cargo fmt failed"));
        assert!(summary.contains("rustfmt passed"));
        assert_eq!(summary.matches("cargo test ").count(), 1);
    }

    #[tokio::test]
    async fn saved_data_is_sanitized_and_output_is_bounded() {
        let handoff = Handoff::from_saved(Some(
            r#"[{"read":["/etc/passwd",1,2]},{"stat":"src/ok.rs"},
                {"read":["src/ok.rs",0,null]},
                {"check":["test",false]}]"#,
        ));
        let saved = handoff.save().unwrap();
        assert!(!saved.contains("/etc/passwd") && !saved.contains("src/m.rs"));
        assert!(saved.contains("src/ok.rs") && saved.contains("\"test\""));
        for legacy in [
            r#"[{"move":["src/m.rs","src/n.rs"]}]"#,
            r#"[{"delete":"src/d.rs"}]"#,
        ] {
            assert!(Handoff::from_saved(Some(legacy)).save().is_none());
        }
        assert!(Handoff::from_saved(Some("not json")).save().is_none());
        assert_eq!(Handoff::from_saved(Some("[]")).save(), None);
        let huge = "x".repeat(MAX_SAVED + 1);
        assert!(Handoff::from_saved(Some(&huge)).save().is_none());

        let (tools, _dir) = toolbox(None).await;
        let handoff = Handoff::default();
        for index in 0..40 {
            let path = format!("源/{index}/{}", "文件".repeat(25));
            handoff.record(
                &call(
                    "read",
                    json!({"path": path, "start_line": 1, "end_line": 99999}),
                ),
                true,
            );
        }
        let saved = handoff.save().unwrap();
        assert!(saved.len() <= MAX_SAVED);
        let summary = handoff.summary(&tools, None).unwrap();
        assert!(summary.len() <= MAX_SUMMARY);
        assert!(summary.contains("源/39/"));
        assert!(!summary.contains("源/24/"));
        assert!(summary.ends_with("[more past record omitted]") || summary.len() < MAX_SUMMARY);
    }
}
