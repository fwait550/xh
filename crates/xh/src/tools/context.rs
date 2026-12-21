//! Project and profile instruction files. Only the catalog is sent by default.
//! A role can narrow the session tools and MCP servers. It cannot grant extras.
use super::files::open;
use crate::protocol::Workspace;
use anyhow::{Context as _, Result, ensure};
use rustix::fs::Dir;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
};

pub(crate) const DEFAULT_AGENT_PROFILE: &str = "default";
const MAX_ENTRIES: usize = 64;
const MAX_DOCUMENT: u64 = 64 * 1024;

#[derive(Default, Serialize)]
pub(crate) struct Catalog {
    #[serde(skip)]
    rules: String,
    pub skills: BTreeMap<String, Document>,
    pub agents: BTreeMap<String, Document>,
}

#[derive(Serialize)]
pub(crate) struct Document {
    pub description: String,
    #[serde(skip)]
    pub body: String,
    #[serde(skip)]
    access: Result<Access, &'static str>,
}

#[derive(Default)]
pub(super) struct Access {
    tools: Option<Vec<String>>,
    servers: Option<Vec<String>>,
}

impl Access {
    // An absent list inherits the session's choices. An empty list denies all.
    fn allows(list: &Option<Vec<String>>, name: &str) -> bool {
        list.as_ref()
            .is_none_or(|entries| entries.iter().any(|entry| entry == "*" || entry == name))
    }

    pub fn tool(&self, name: &str) -> bool {
        Self::allows(&self.tools, name)
    }
    pub fn server(&self, name: &str) -> bool {
        Self::allows(&self.servers, name)
    }

    fn parse(header: &str) -> Result<Self, &'static str> {
        let mut access = Self::default();
        for line in header.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let list = match key.trim() {
                "tools" => &mut access.tools,
                "mcp_servers" => &mut access.servers,
                _ => continue,
            };
            if list.is_some() {
                return Err("duplicate tools or mcp_servers field");
            }
            let raw = value
                .trim()
                .strip_prefix('[')
                .and_then(|v| v.strip_suffix(']'))
                .ok_or("expected an inline list for tools or mcp_servers")?;
            let mut names = Vec::new();
            if !raw.trim().is_empty() {
                for part in raw.split(',') {
                    let part = part.trim();
                    let name = part
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .or_else(|| part.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                        .unwrap_or(part);
                    if name != "*"
                        && (name.is_empty()
                            || name.len() > 24
                            || !name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
                    {
                        return Err("invalid tool or MCP server name");
                    }
                    if key.trim() == "tools" && !matches!(name, "read" | "edit" | "shell" | "*") {
                        return Err("tools must list read, edit or shell");
                    }
                    names.push(name.to_owned());
                }
            }
            *list = Some(names);
        }
        Ok(access)
    }
}

impl Document {
    fn parse(input: &str) -> Self {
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
                Access::parse(header)
            },
            description,
            body: body.trim().to_owned(),
        }
    }
}

fn read(dir: &File, name: &str) -> Result<Option<String>> {
    let Ok(file) = open(dir, name, false) else {
        return Ok(None);
    };
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(MAX_DOCUMENT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_DOCUMENT as usize,
        "instruction document exceeds 64 KiB"
    );
    Ok(Some(
        String::from_utf8(bytes).context("instruction document must be UTF-8")?,
    ))
}

fn scan(
    root: &File,
    path: &str,
    skills: bool,
    entries: &mut BTreeMap<String, Document>,
) -> Result<()> {
    let mut dir = root.try_clone()?;
    for part in path.split('/') {
        let Ok(next) = open(&dir, part, true) else {
            return Ok(());
        };
        dir = next;
    }
    let mut names = BTreeSet::new();
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if name.len() <= 67
            && !name.starts_with('.')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            names.insert(name.to_owned());
            if names.len() > 512 {
                names.pop_last();
            }
        }
    }
    for file in names {
        if entries.len() >= MAX_ENTRIES {
            break;
        }
        let name = if skills {
            file.as_str()
        } else if let Some(stem) = file.strip_suffix(".md") {
            stem
        } else {
            continue;
        };
        if entries.contains_key(name) || name.len() > 64 || name.contains("..") {
            continue;
        }
        let data = if skills {
            let Ok(sub) = open(&dir, &file, true) else {
                continue;
            };
            read(&sub, "SKILL.md")
        } else {
            read(&dir, &file)
        };
        if let Ok(Some(text)) = data {
            let doc = Document::parse(&text);
            if !doc.body.is_empty() {
                entries.insert(name.to_owned(), doc);
            }
        }
    }
    Ok(())
}

impl Catalog {
    pub fn load(ws: &Workspace, profile: &Path) -> Result<Self> {
        let dir = ws.open_root()?;
        let mut catalog = Self::default();
        let home = if profile.exists() && profile != ws.root {
            Some(File::open(profile)?)
        } else {
            None
        };
        if let Some(home) = &home {
            catalog.rules(home, "Profile")?;
        }
        catalog.rules(&dir, "Project")?;
        scan(&dir, ".xh/skills", true, &mut catalog.skills)?;
        scan(&dir, ".agents/skills", true, &mut catalog.skills)?;
        scan(&dir, ".xh/agents", false, &mut catalog.agents)?;
        if let Some(home) = &home {
            scan(home, "skills", true, &mut catalog.skills)?;
            scan(home, "agents", false, &mut catalog.agents)?;
        }
        // The built-in role is always available and cannot be shadowed by a file.
        catalog.agents.remove(DEFAULT_AGENT_PROFILE);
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

    pub fn agent_role(&self, profile: &str) -> Option<&str> {
        match profile {
            DEFAULT_AGENT_PROFILE => {
                Some("Investigate the assigned question and report concise evidence.")
            }
            other => self.agents.get(other).map(|doc| doc.body.as_str()),
        }
    }

    pub fn validate_profile(&self, profile: &str) -> Result<()> {
        self.access(profile).map(drop)
    }

    pub(super) fn access(&self, profile: &str) -> Result<&Access> {
        static INHERIT: Access = Access {
            tools: None,
            servers: None,
        };
        if profile == DEFAULT_AGENT_PROFILE {
            return Ok(&INHERIT);
        }
        let doc = self.agents.get(profile).with_context(|| {
            format!("Agent profile '{profile}' is unavailable. Restore it or use a new name.")
        })?;
        doc.access
            .as_ref()
            .map_err(|reason| anyhow::anyhow!("Invalid agent profile '{profile}': {reason}"))
    }

    pub fn instructions(&self, delegate: bool) -> String {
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
        list(
            "Available skills (read with the skill parameter)",
            &self.skills,
        );
        if delegate {
            list(
                "Optional agent profiles for new workers. Omit profile unless a listed role fits the task.",
                &self.agents,
            );
        }
        prompt
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_access_keeps_missing_and_empty_lists_distinct() {
        let inherited = Access::parse("description: inherit").unwrap();
        assert!(inherited.tool("shell") && inherited.server("local"));
        let limited = Access::parse("tools: [read, 'edit']\nmcp_servers: [\"test\"]").unwrap();
        assert!(limited.tool("read") && limited.tool("edit") && !limited.tool("shell"));
        assert!(limited.server("test") && !limited.server("test_other"));
        let none = Access::parse("tools: []\nmcp_servers: []").unwrap();
        assert!(!none.tool("read") && !none.server("local"));
        for bad in [
            "tools: [write]",
            "tools: read",
            "mcp_servers: [",
            "tools: []\ntools: [shell]",
        ] {
            assert!(Access::parse(bad).is_err());
        }
    }
    use crate::protocol::ToolMode;
    use std::{fs, os::unix::fs::symlink};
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
        let prompt = catalog.instructions(true);
        assert!(
            prompt.contains("project skill")
                && prompt.contains("personal instructions")
                && prompt.contains("project instructions")
        );
        assert!(!prompt.contains("secret-body") && !prompt.contains("tools: full"));
        Ok(())
    }
}
