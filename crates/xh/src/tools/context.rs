//! Project and profile instruction files. Only the catalog is sent by default.
//! A role can narrow the session tools and MCP servers. It cannot grant extras.
use crate::{
    protocol::{ApprovalPolicy, ReportPolicy, Workspace},
    provider::ProjectSubagent,
};
use anyhow::{Context as _, Result, ensure};
#[cfg(unix)]
use rustix::fs::Dir;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
    sync::OnceLock,
};

pub(crate) const DEFAULT_AGENT_PROFILE: &str = "default";
const MAX_ENTRIES: usize = 64;
const MAX_DOCUMENT: u64 = 64 * 1024;

#[derive(Serialize)]
pub(crate) struct Catalog {
    #[serde(skip)]
    rules: String,
    pub skills: BTreeMap<String, Document>,
    pub agents: BTreeMap<String, Document>,
    #[serde(skip)]
    invalid_agents: BTreeMap<String, String>,
    #[serde(skip)]
    project_subagent: Result<Option<ProjectSubagent>, String>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            rules: String::new(),
            skills: BTreeMap::new(),
            agents: BTreeMap::new(),
            invalid_agents: BTreeMap::new(),
            project_subagent: Ok(None),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Document {
    pub description: String,
    #[serde(skip)]
    pub body: String,
    #[serde(skip)]
    access: Result<Access, &'static str>,
}

fn default_source() -> String {
    "default".into()
}

impl Default for Access {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            effort: None,
            report: None,
            approval: None,
            source: default_source(),
            tools: None,
            servers: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Access {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<ReportPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalPolicy>,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "mcp_servers",
        alias = "servers"
    )]
    servers: Option<Vec<String>>,
}

impl Access {
    // An absent list inherits the session's choices. An empty list denies all.
    // `*` allows every name and `!name` denies it even when also listed.
    fn allows(list: &Option<Vec<String>>, name: &str) -> bool {
        list.is_none() || Self::explicit(list, name) == Some(true)
    }

    // Only an explicit mention of this exact name or `*` decides it.
    fn explicit(list: &Option<Vec<String>>, name: &str) -> Option<bool> {
        let entries = list.as_ref()?;
        let mut allowed = false;
        let mut denied = false;
        for entry in entries {
            let (deny, target) = match entry.strip_prefix('!') {
                Some(target) => (true, target),
                None => (false, entry.as_str()),
            };
            if target == "*" || target == name {
                if deny {
                    denied = true;
                } else {
                    allowed = true;
                }
            }
        }
        if denied {
            Some(false)
        } else if allowed {
            Some(true)
        } else {
            None
        }
    }

    pub fn tool(&self, name: &str) -> bool {
        Self::allows(&self.tools, name)
    }
    pub fn server(&self, name: &str) -> bool {
        Self::allows(&self.servers, name)
    }

    /// Freeze concrete grants. A wildcard cannot grant a new server added
    /// after creation, and changing the session to full cannot promote a reader.
    pub(super) fn ceiling(
        &self,
        mode: crate::protocol::ToolMode,
        servers: &super::mcp::Servers,
    ) -> Self {
        use crate::protocol::ToolMode;
        let mut names = vec!["read", "stat", "grep", "glob", "skill", "subagent"];
        if matches!(mode, ToolMode::Edit | ToolMode::Full) {
            names.extend(["edit", "write"]);
        }
        if mode == ToolMode::Full {
            names.push("shell");
        }
        let allowed: Vec<String> = names
            .into_iter()
            .filter(|name| self.tool(name))
            .map(String::from)
            .collect();
        Self {
            tools: Some(allowed),
            servers: Some(
                servers
                    .keys()
                    .filter(|name| self.server(name))
                    .cloned()
                    .collect(),
            ),
            source: self.source.clone(),
            ..Self::default()
        }
    }

    fn parse(header: &str, source: &str) -> Result<Self, &'static str> {
        let mut access = Self {
            source: source.to_owned(),
            ..Self::default()
        };
        for line in header.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            match key {
                "provider" => {
                    if access.provider.is_some() {
                        return Err("duplicate provider field");
                    }
                    let provider = scalar(value)?;
                    if crate::protocol::validate_id(provider).is_err() {
                        return Err("invalid provider name");
                    }
                    access.provider = Some(provider.to_owned());
                }
                "model" => {
                    if access.model.is_some() {
                        return Err("duplicate model field");
                    }
                    let model = scalar(value)?;
                    if model.is_empty()
                        || model.len() > 256
                        || model.chars().any(|c| c.is_control() || c.is_whitespace())
                    {
                        return Err("invalid model name");
                    }
                    access.model = Some(model.to_owned());
                }
                "effort" => {
                    if access.effort.is_some() {
                        return Err("duplicate effort field");
                    }
                    let effort = scalar(value)?;
                    if effort.is_empty()
                        || effort.len() > 32
                        || !effort
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    {
                        return Err("invalid effort level");
                    }
                    access.effort = Some(effort.to_owned());
                }
                "report" => {
                    if access.report.is_some() {
                        return Err("duplicate report field");
                    }
                    access.report = Some(match scalar(value)? {
                        "final" => ReportPolicy::Final,
                        "every_turn" => ReportPolicy::EveryTurn,
                        "never" => ReportPolicy::Never,
                        _ => return Err("report must be final, every_turn or never"),
                    });
                }
                "approval" => {
                    if access.approval.is_some() {
                        return Err("duplicate approval field");
                    }
                    access.approval = Some(match scalar(value)? {
                        "auto" => ApprovalPolicy::Auto,
                        "parent" => ApprovalPolicy::Parent,
                        "user" => ApprovalPolicy::User,
                        _ => return Err("approval must be auto, parent or user"),
                    });
                }
                "tools" => {
                    if access.tools.is_some() {
                        return Err("duplicate tools or mcp_servers field");
                    }
                    access.tools = Some(parse_list(value, true)?);
                }
                "mcp_servers" => {
                    if access.servers.is_some() {
                        return Err("duplicate tools or mcp_servers field");
                    }
                    access.servers = Some(parse_list(value, false)?);
                }
                _ => continue,
            }
        }
        Ok(access)
    }
}

fn scalar(value: &str) -> Result<&str, &'static str> {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(rest) = value.strip_prefix(quote) {
            return rest
                .strip_suffix(quote)
                .ok_or("unterminated quoted header value");
        }
    }
    if value.ends_with(['"', '\'']) {
        return Err("unterminated quoted header value");
    }
    Ok(value)
}

fn parse_list(value: &str, tools: bool) -> Result<Vec<String>, &'static str> {
    let raw = value
        .trim()
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .ok_or("expected an inline list for tools or mcp_servers")?;
    let mut names = Vec::new();
    if !raw.trim().is_empty() {
        for part in raw.split(',') {
            let part = part.trim();
            let part = part
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| part.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(part);
            let (deny, target) = match part.strip_prefix('!') {
                Some(target) => (true, target),
                None => (false, part),
            };
            if target != "*"
                && (target.is_empty()
                    || target.len() > 24
                    || !target
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
            {
                return Err("invalid tool or MCP server name");
            }
            if tools
                && target != "*"
                && !matches!(
                    target,
                    "read"
                        | "stat"
                        | "grep"
                        | "glob"
                        | "edit"
                        | "write"
                        | "shell"
                        | "skill"
                        | "subagent"
                )
            {
                return Err(
                    "tools must list read, stat, grep, glob, edit, write, shell, skill or subagent",
                );
            }
            let mut entry = String::new();
            if deny {
                entry.push('!');
            }
            entry.push_str(target);
            names.push(entry);
        }
    }
    Ok(names)
}

impl Document {
    fn parse(input: &str, source: &str) -> Self {
        let input = input.trim_start_matches('\u{feff}').replace("\r\n", "\n");
        let (header, body) = input
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---\n"))
            .unwrap_or(("", input.as_str()));
        let mut lines = header.lines();
        let mut description = String::new();
        while let Some(line) = lines.next() {
            if let Some(value) = line.strip_prefix("description:") {
                let value = value.trim();
                description = if matches!(value, "|" | ">" | "|-" | ">-") {
                    lines
                        .take_while(|s| s.starts_with([' ', '\t']))
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    value.trim_matches(['\'', '"']).to_owned()
                };
                description.truncate(description.floor_char_boundary(256));
                break;
            }
        }
        Self {
            access: if input.starts_with("---\n") && header.is_empty() && body == input {
                Err("unclosed profile header")
            } else {
                Access::parse(header, source)
            },
            description,
            body: body.trim().to_owned(),
        }
    }
}

// Automatic instruction discovery has its own rules, independent of tool paths.
#[cfg(windows)]
use crate::winfs::{missing, open_child as open};
#[cfg(unix)]
fn open(parent: &File, name: &str, directory: bool) -> Result<File> {
    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;
    let kind =
        FileType::from_raw_mode(fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode);
    ensure!(
        kind == FileType::Directory || !directory && kind == FileType::RegularFile,
        "expected a regular file or directory, no symlinks"
    );
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    let file = File::from(fs::openat(parent, name, flags, Mode::empty())?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_dir() || meta.is_file() && meta.nlink() == 1,
        "linked or special file"
    );
    Ok(file)
}
#[cfg(unix)]
fn missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<rustix::io::Errno>()
        .is_some_and(|error| matches!(*error, rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR))
}

fn read(dir: &File, name: &str) -> Result<Option<String>> {
    let Ok(file) = open(dir, name, false) else {
        return Ok(None);
    };
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    read_text(file).map(Some)
}

fn read_agent(dir: &File, name: &str) -> Result<String> {
    let file = open(dir, name, false)?;
    ensure!(
        file.metadata()?.is_file(),
        "agent profile is not a regular file"
    );
    read_text(file)
}

fn read_text(file: File) -> Result<String> {
    let mut bytes = Vec::new();
    file.take(MAX_DOCUMENT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_DOCUMENT as usize,
        "instruction document exceeds 64 KiB"
    );
    String::from_utf8(bytes).context("instruction document must be UTF-8")
}

fn scan(
    root: &File,
    path: &str,
    skills: bool,
    source: &str,
    entries: &mut BTreeMap<String, Document>,
    mut invalid: Option<&mut BTreeMap<String, String>>,
) -> Result<()> {
    let mut dir = root.try_clone()?;
    for part in path.split('/') {
        match open(&dir, part, true) {
            Ok(next) => dir = next,
            Err(error) if missing(&error) => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    let mut names = BTreeSet::new();
    #[cfg(unix)]
    let entries_iter = Dir::read_from(&dir)?
        .map(|entry| entry.map(|e| e.file_name().to_str().ok().map(str::to_owned)));
    #[cfg(windows)]
    let entries_iter = std::fs::read_dir(crate::winfs::path(&dir)?)?
        .map(|entry| entry.map(|e| e.file_name().into_string().ok()));
    for entry in entries_iter {
        let Some(name) = entry? else {
            continue;
        };
        if name.len() <= 67
            && !name.starts_with('.')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            names.insert(name);
            if names.len() > 512 {
                names.pop_last();
            }
        }
    }
    for file in names {
        if entries.len() + invalid.as_ref().map_or(0, |map| map.len()) >= MAX_ENTRIES {
            break;
        }
        let name = if skills {
            file.as_str()
        } else if let Some(stem) = file.strip_suffix(".md") {
            stem
        } else {
            continue;
        };
        if entries.contains_key(name)
            || invalid.as_ref().is_some_and(|map| map.contains_key(name))
            || name.len() > 64
            || name.contains("..")
        {
            continue;
        }
        if skills {
            let Ok(sub) = open(&dir, &file, true) else {
                continue;
            };
            if let Ok(Some(text)) = read(&sub, "SKILL.md") {
                let doc = Document::parse(&text, source);
                if !doc.body.is_empty() {
                    entries.insert(name.to_owned(), doc);
                }
            }
        } else {
            match read_agent(&dir, &file) {
                Ok(text) => {
                    let doc = Document::parse(&text, source);
                    if doc.body.is_empty() {
                        if let Some(invalid) = invalid.as_deref_mut() {
                            invalid.insert(name.to_owned(), "empty agent profile".into());
                        }
                    } else {
                        entries.insert(name.to_owned(), doc);
                    }
                }
                Err(error) => {
                    if let Some(invalid) = invalid.as_deref_mut() {
                        invalid.insert(name.to_owned(), format!("{error:#}"));
                    }
                }
            }
        }
    }
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProjectSettings {
    subagent: Option<ProjectSubagent>,
}

fn load_project_subagent(root: &File) -> Result<Option<ProjectSubagent>, String> {
    let xh_dir = match open(root, ".xh", true) {
        Ok(dir) => dir,
        Err(error) if missing(&error) => return Ok(None),
        Err(error) => return Err(format!("{error:#}")),
    };
    let file = match open(&xh_dir, "settings.json", false) {
        Ok(file) => file,
        Err(error) if missing(&error) => return Ok(None),
        Err(error) => return Err(format!("{error:#}")),
    };
    let text = read_text(file).map_err(|error| format!("{error:#}"))?;
    let parsed: ProjectSettings = serde_json::from_str(&text).map_err(|e| {
        format!(
            "invalid JSON at line {}, column {}: {e}",
            e.line(),
            e.column()
        )
    })?;
    Ok(parsed.subagent)
}

impl Catalog {
    pub fn load(ws: &Workspace, profile: &Path) -> Result<Self> {
        let dir = ws.open_root()?;
        let mut catalog = Self::default();
        if ws.root.join(".xh") != profile {
            catalog.project_subagent = load_project_subagent(&dir);
        }
        let home = if profile.exists() && profile != ws.root {
            #[cfg(unix)]
            let home = File::open(profile)?;
            #[cfg(windows)]
            let home = crate::winfs::open_dir(profile)?;
            Some(home)
        } else {
            None
        };
        if let Some(home) = &home {
            catalog.rules(home, "Profile")?;
        }
        catalog.rules(&dir, "Project")?;
        scan(
            &dir,
            ".xh/skills",
            true,
            "project",
            &mut catalog.skills,
            None,
        )?;
        scan(
            &dir,
            ".agents/skills",
            true,
            "project",
            &mut catalog.skills,
            None,
        )?;
        scan(
            &dir,
            ".xh/agents",
            false,
            "project",
            &mut catalog.agents,
            Some(&mut catalog.invalid_agents),
        )?;
        if let Some(home) = &home {
            scan(home, "skills", true, "user", &mut catalog.skills, None)?;
            scan(
                home,
                "agents",
                false,
                "user",
                &mut catalog.agents,
                Some(&mut catalog.invalid_agents),
            )?;
        }
        // The built-in role is always available and cannot be shadowed by a file.
        catalog.agents.remove(DEFAULT_AGENT_PROFILE);
        catalog.invalid_agents.remove(DEFAULT_AGENT_PROFILE);
        Ok(catalog)
    }
    fn rules(&mut self, dir: &File, source: &str) -> Result<()> {
        if let Some(text) = read(dir, "AGENTS.md")? {
            self.rules
                .push_str(&format!("\n\n{source} AGENTS.md\n{text}"));
        }
        Ok(())
    }
    pub fn profile_names(&self) -> Vec<&str> {
        std::iter::once(DEFAULT_AGENT_PROFILE)
            .chain(self.agents.keys().map(String::as_str))
            .collect()
    }

    // An unreadable role still reserves its name. In particular /agent must
    // report its error instead of silently selecting the default permissions.
    pub fn has_profile(&self, profile: &str) -> bool {
        profile == DEFAULT_AGENT_PROFILE
            || self.agents.contains_key(profile)
            || self.invalid_agents.contains_key(profile)
    }

    pub fn agent_role(&self, profile: &str) -> Option<&str> {
        if profile == DEFAULT_AGENT_PROFILE {
            return Some(
                "Complete the assigned task within your permissions. Report what you did, what you verified and any remaining uncertainty.",
            );
        }
        self.agents.get(profile).map(|doc| doc.body.as_str())
    }

    pub(crate) fn project_subagent(&self) -> Result<Option<&ProjectSubagent>> {
        match &self.project_subagent {
            Ok(subagent) => Ok(subagent.as_ref()),
            Err(reason) => Err(anyhow::anyhow!(
                "Invalid project .xh/settings.json: {reason}"
            )),
        }
    }

    pub(crate) fn access(&self, profile: &str) -> Result<&Access> {
        static INHERIT: OnceLock<Access> = OnceLock::new();
        if profile == DEFAULT_AGENT_PROFILE {
            return Ok(INHERIT.get_or_init(Access::default));
        }
        if let Some(reason) = self.invalid_agents.get(profile) {
            return Err(anyhow::anyhow!(
                "Invalid agent profile '{profile}': {reason}"
            ));
        }
        let doc = self.agents.get(profile).with_context(|| {
            format!("Agent profile '{profile}' is unavailable. Restore it or use a new name.")
        })?;
        doc.access
            .as_ref()
            .map_err(|reason| anyhow::anyhow!("Invalid agent profile '{profile}': {reason}"))
    }

    pub fn instructions(&self, delegate: bool, skills: bool) -> String {
        let mut prompt = self.rules.clone();
        let mut list = |label: &str, entries: &BTreeMap<String, Document>| {
            if entries.is_empty() {
                return;
            }
            prompt.push_str(&format!("\n\n{label}"));
            for (name, doc) in entries {
                prompt.push_str(&format!("\n- {name}: {}", doc.description));
            }
        };
        if skills {
            list(
                "Available skills (load by name with the standalone skill tool)",
                &self.skills,
            );
        }
        if delegate {
            list(
                "Optional agent profiles for new workers. Omit profile if none fits.",
                &self.agents,
            );
            prompt.push_str(concat!(
                "\n\nHandle simple queries and small tasks directly by default. Use the standalone subagent tool for complex, splittable tasks as needed. Prefer a configured profile that fits the task when delegating. ",
                "Follow explicit delegation requirements from the user, parent agent or project instructions. ",
                "Let the worker inspect the target before editing, and pass paths, known line ranges, scope, expected behavior and checks. Keep concurrent edits disjoint. ",
                "Prefer synchronous {\"name\":\"worker\",\"task\":\"...\"} for a self-contained job needing no parent decisions. Use wait only when you have no independent work after asynchronous delegation. ",
                "Review actual changes yourself and run relevant checks when permitted; batch independent checks. ",
                "If checks fail, request rework from the same worker and recheck the affected results. Report any checks you could not run and never treat a subagent report as acceptance."
            ));
        }
        prompt
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::protocol::ToolMode;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn agent_access_keeps_missing_and_empty_lists_distinct() {
        let inherited = Access::parse("description: inherit", "project").unwrap();
        assert_eq!(inherited.source, "project");
        assert!(inherited.model.is_none() && inherited.effort.is_none());
        assert!(inherited.report.is_none() && inherited.approval.is_none());
        assert!(
            inherited.tool("shell")
                && inherited.tool("skill")
                && inherited.tool("subagent")
                && inherited.server("local")
        );
        let limited = Access::parse(
            "provider: magpie\nmodel: group/deepseek-flash\neffort: high\nreport: every_turn\napproval: parent\ntools: [read, 'edit', skill, subagent]\nmcp_servers: [\"test\"]",
            "user",
        )
        .unwrap();
        assert_eq!(limited.provider.as_deref(), Some("magpie"));
        assert_eq!(limited.model.as_deref(), Some("group/deepseek-flash"));
        assert_eq!(limited.effort.as_deref(), Some("high"));
        assert_eq!(limited.report, Some(ReportPolicy::EveryTurn));
        assert_eq!(limited.approval, Some(ApprovalPolicy::Parent));
        assert_eq!(limited.source, "user");
        assert!(limited.tool("read") && limited.tool("edit") && !limited.tool("shell"));
        assert!(limited.tool("skill") && limited.tool("subagent"));
        assert!(limited.server("test") && !limited.server("test_other"));
        let none = Access::parse("tools: []\nmcp_servers: []", "project").unwrap();
        assert!(!none.tool("read") && !none.tool("skill") && !none.server("local"));
        for bad in [
            "tools: [write_file]",
            "tools: read",
            "mcp_servers: [",
            "tools: []\ntools: [shell]",
            "mcp_servers: [*]\nmcp_servers: []",
            "tools: [!]",
            "tools: [!!read]",
            "provider:",
            "provider: bad provider",
            "provider: a\nprovider: b",
            "model:",
            "model: \"unterminated",
            "model: bad model",
            "model: a\nmodel: b",
            "effort:",
            "effort: a b",
            "effort: high\neffort: low",
            "report: sometimes",
            "report: final\nreport: never",
            "approval: nobody",
            "approval: user\napproval: auto",
        ] {
            assert!(Access::parse(bad, "project").is_err(), "{bad}");
        }
    }

    #[test]
    fn agent_access_supports_wildcards_negation_and_independent_skill() {
        let wildcard = Access::parse(
            "tools: [*, !shell, !subagent]\nmcp_servers: [*, !danger]",
            "project",
        )
        .unwrap();
        assert!(wildcard.tool("read") && wildcard.tool("edit") && wildcard.tool("skill"));
        assert!(!wildcard.tool("shell") && !wildcard.tool("subagent"));
        assert!(wildcard.server("safe") && !wildcard.server("danger"));

        let deny_wins = Access::parse(
            "tools: [read, !read, edit]\nmcp_servers: [test, !test]",
            "project",
        )
        .unwrap();
        assert!(!deny_wins.tool("read") && deny_wins.tool("edit"));
        assert!(!deny_wins.server("test"));

        let deny_only = Access::parse("tools: [!shell]\nmcp_servers: [!local]", "project").unwrap();
        assert!(!deny_only.tool("read") && !deny_only.tool("skill"));
        assert!(!deny_only.server("local"));

        let read_only = Access::parse("tools: [read]", "project").unwrap();
        assert!(read_only.tool("read") && !read_only.tool("skill") && !read_only.tool("subagent"));
        let skill_only = Access::parse("tools: [skill]", "project").unwrap();
        assert!(skill_only.tool("skill") && !skill_only.tool("read"));
        let edit_only = Access::parse("tools: [edit]", "project").unwrap();
        assert!(!edit_only.tool("read") && !edit_only.tool("skill"));
        let wildcard_without_read = Access::parse("tools: [*, !read]", "project").unwrap();
        assert!(!wildcard_without_read.tool("read") && wildcard_without_read.tool("skill"));
        let empty = Access::parse("tools: []", "project").unwrap();
        assert!(!empty.tool("read") && !empty.tool("skill"));
    }

    #[test]
    fn search_and_mutation_permissions_are_independent_and_frozen() {
        let profile = Access::parse("tools: [grep, glob, edit, !write]", "user").unwrap();
        let full = profile.ceiling(ToolMode::Full, &Default::default());
        assert!(full.tool("grep") && full.tool("glob") && full.tool("edit"));
        assert!(!full.tool("read") && !full.tool("write") && !full.tool("shell"));
        let wildcard = Access::parse("tools: [*]", "user")
            .unwrap()
            .ceiling(ToolMode::Full, &Default::default());
        assert!(wildcard.tool("write") && wildcard.tool("shell"));
        assert!(!wildcard.tool("move") && !wildcard.tool("delete"));
        for legacy in ["move", "delete"] {
            let source = format!("tools: [{legacy}]");
            assert!(Access::parse(&source, "user").is_err(), "{legacy}");
        }
        let read = Access::default().ceiling(ToolMode::Read, &Default::default());
        assert!(read.tool("read") && read.tool("grep") && read.tool("glob") && read.tool("stat"));
        assert!(!read.tool("edit") && !read.tool("write"));
        let editor = Access::default().ceiling(ToolMode::Edit, &Default::default());
        assert!(editor.tool("edit") && editor.tool("write") && !editor.tool("shell"));
        let write_only = Access::parse("tools: [write]", "user").unwrap();
        assert!(write_only.tool("write") && !write_only.tool("edit"));
    }

    #[test]
    fn agent_access_round_trips_and_defaults_to_builtin_source() -> Result<()> {
        let access = Access::parse(
            "model: m\neffort: high\nreport: never\napproval: user\ntools: [read, !shell]\nmcp_servers: [*, !danger]",
            "user",
        )
        .unwrap();
        let value = serde_json::to_value(&access)?;
        assert!(value.get("mcp_servers").is_some() && value.get("servers").is_none());
        let encoded = serde_json::to_string(&access)?;
        let restored: Access = serde_json::from_str(&encoded)?;
        assert_eq!(restored, access);
        assert_eq!(restored.source, "user");
        assert!(restored.tool("read") && !restored.tool("shell"));
        assert!(restored.server("safe") && !restored.server("danger"));
        let default: Access = serde_json::from_str("{}")?;
        assert_eq!(default, Access::default());
        assert_eq!(default.source, "default");
        Ok(())
    }

    #[test]
    fn catalog_priority_and_instructions_are_separate_from_bodies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("project");
        let profile = dir.path().join("profile");
        for path in [
            root.join(".agents/skills/demo"),
            profile.join("skills/demo"),
        ] {
            fs::create_dir_all(&path)?;
            fs::write(path.join("SKILL.md"), "---\ndescription: global\n---\nbody")?;
        }
        fs::write(
            root.join(".agents/skills/demo/SKILL.md"),
            "---\r\ndescription: >\r\n  project skill\r\ntools: full\r\n---\r\nsecret-body",
        )?;
        fs::write(root.join("AGENTS.md"), "project instructions")?;
        fs::write(profile.join("AGENTS.md"), "personal instructions")?;
        symlink(
            profile.join("skills/demo"),
            root.join(".agents/skills/link"),
        )?;
        let catalog = Catalog::load(
            &Workspace::at(root.canonicalize()?, ToolMode::Read)?,
            &profile,
        )?;
        assert_eq!(catalog.skills.len(), 1);
        assert_eq!(catalog.skills["demo"].body, "secret-body");
        let prompt = catalog.instructions(true, true);
        assert!(
            prompt.contains("project skill")
                && prompt.contains("personal instructions")
                && prompt.contains("project instructions")
        );
        assert!(!prompt.contains("secret-body") && !prompt.contains("tools: full"));
        for text in [
            "standalone skill tool",
            "standalone subagent tool",
            "Prefer a configured profile",
            "Handle simple queries and small tasks directly",
            "Follow explicit delegation requirements",
            "Review actual changes yourself",
            "request rework",
            "never treat a subagent report as acceptance",
        ] {
            assert!(prompt.contains(text), "missing: {text}");
        }
        assert!(!prompt.contains("first tool batch"));
        let rules = catalog.instructions(false, false);
        assert!(
            rules.contains("project instructions")
                && rules.contains("personal instructions")
                && !rules.contains("project skill")
                && !rules.contains("standalone skill tool")
                && !rules.contains("standalone subagent tool")
                && !rules.contains("Handle simple queries and small tasks directly")
                && !rules.contains("Prefer a configured profile")
        );
        Ok(())
    }

    #[test]
    fn catalog_records_sources_and_fails_closed_for_bad_roles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("project");
        let profile = dir.path().join("profile");
        let project_agents = root.join(".xh/agents");
        let user_agents = profile.join("agents");
        fs::create_dir_all(&project_agents)?;
        fs::create_dir_all(&user_agents)?;
        fs::write(
            project_agents.join("limited.md"),
            "---\ndescription: project role\nmodel: group/deepseek-flash\neffort: high\nreport: every_turn\napproval: parent\ntools: [read, !shell]\nmcp_servers: [*, !danger]\n---\nproject body",
        )?;
        fs::write(
            user_agents.join("personal.md"),
            "---\ndescription: user role\ntools: [read]\n---\nuser body",
        )?;
        fs::write(
            user_agents.join("limited.md"),
            "---\ntools: [shell]\n---\nuser limited",
        )?;
        fs::write(
            project_agents.join("oversized.md"),
            format!("---\ndescription: too big\n---\n{}", "x".repeat(70 * 1024)),
        )?;
        fs::write(
            user_agents.join("oversized.md"),
            "---\ntools: [shell]\n---\nuser fallback",
        )?;
        fs::write(project_agents.join("empty.md"), "")?;
        fs::write(
            user_agents.join("empty.md"),
            "---\ntools: [shell]\n---\nuser fallback",
        )?;
        fs::write(
            project_agents.join("bad.md"),
            "---\ndescription: invalid\ntools: [write_file]\n---\nbad body",
        )?;
        fs::write(
            user_agents.join("bad.md"),
            "---\ntools: [shell]\n---\nuser fallback",
        )?;
        fs::write(project_agents.join("nonutf8.md"), [0xff, 0xfe, 0x00])?;
        fs::write(
            user_agents.join("nonutf8.md"),
            "---\ntools: [shell]\n---\nuser fallback",
        )?;
        fs::write(project_agents.join("unclosed.md"), "---\ndescription: x\n")?;
        fs::write(
            user_agents.join("unclosed.md"),
            "---\ntools: [shell]\n---\nuser fallback",
        )?;

        let catalog = Catalog::load(
            &Workspace::at(root.canonicalize()?, ToolMode::Read)?,
            &profile,
        )?;
        let default = catalog.access(DEFAULT_AGENT_PROFILE)?;
        assert_eq!(default.source, "default");
        assert!(default.tool("shell") && default.server("local"));

        let limited = catalog.access("limited")?;
        assert_eq!(limited.source, "project");
        assert_eq!(limited.model.as_deref(), Some("group/deepseek-flash"));
        assert_eq!(limited.effort.as_deref(), Some("high"));
        assert_eq!(limited.report, Some(ReportPolicy::EveryTurn));
        assert_eq!(limited.approval, Some(ApprovalPolicy::Parent));
        assert!(limited.tool("read") && !limited.tool("shell"));
        assert!(limited.server("safe") && !limited.server("danger"));

        let personal = catalog.access("personal")?;
        assert_eq!(personal.source, "user");
        assert!(personal.tool("read") && !personal.tool("skill") && !personal.tool("shell"));

        for name in ["oversized", "empty", "bad", "nonutf8", "unclosed"] {
            assert!(
                catalog.access(name).is_err(),
                "{name} must not fall back to another source"
            );
            assert!(catalog.access(name).is_err());
        }
        for name in ["oversized", "empty", "nonutf8"] {
            assert!(!catalog.agents.contains_key(name));
        }
        assert!(
            catalog
                .access("oversized")
                .unwrap_err()
                .to_string()
                .contains("64 KiB")
        );
        assert!(catalog.access("missing").is_err());

        // Existing CLI output shape stays description-only.
        let json = serde_json::to_value(&catalog.agents["limited"])?;
        assert_eq!(json, serde_json::json!({"description": "project role"}));
        assert!(!json.to_string().contains("project body"));
        Ok(())
    }

    #[test]
    fn catalog_loads_project_subagent_settings_and_fails_closed_on_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("project");
        let profile = dir.path().join("profile");
        fs::create_dir_all(root.join(".xh"))?;
        fs::create_dir_all(&profile)?;

        // Absent .xh/settings.json yields Ok(None).
        let catalog = Catalog::load(
            &Workspace::at(root.canonicalize()?, ToolMode::Read)?,
            &profile,
        )?;
        assert!(catalog.project_subagent()?.is_none());

        // Valid .xh/settings.json loads subagent override.
        fs::write(
            root.join(".xh/settings.json"),
            r#"{"subagent":{"provider":"google","model":"gemini-2.5-pro","effort":"high","report":"every_turn","approval":"parent","quiet_seconds":30}}"#,
        )?;
        let catalog = Catalog::load(
            &Workspace::at(root.canonicalize()?, ToolMode::Read)?,
            &profile,
        )?;
        let sub = catalog
            .project_subagent()?
            .expect("expected project subagent");
        assert_eq!(sub.provider.as_deref(), Some("google"));
        assert_eq!(sub.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(sub.effort.as_deref(), Some("high"));
        assert_eq!(sub.report, Some(ReportPolicy::EveryTurn));
        assert_eq!(sub.approval, Some(ApprovalPolicy::Parent));
        assert_eq!(sub.quiet_seconds, Some(30));

        // Unknown top-level field or malformed JSON fails closed.
        fs::write(root.join(".xh/settings.json"), r#"{"provider":"lab"}"#)?;
        let catalog = Catalog::load(
            &Workspace::at(root.canonicalize()?, ToolMode::Read)?,
            &profile,
        )?;
        assert!(catalog.project_subagent().is_err());

        // Symlinked .xh/settings.json fails closed.
        fs::remove_file(root.join(".xh/settings.json"))?;
        fs::write(profile.join("target.json"), r#"{"subagent":{}}"#)?;
        symlink(profile.join("target.json"), root.join(".xh/settings.json"))?;
        let catalog = Catalog::load(
            &Workspace::at(root.canonicalize()?, ToolMode::Read)?,
            &profile,
        )?;
        assert!(catalog.project_subagent().is_err());
        Ok(())
    }
}
