//! Completion stays in the client. Only a finished command reaches dispatch.
use super::{
    Action, Line, State, Tone, agents, parse_draft_command, sanitize_inline, truncate_line,
};
use crate::protocol::{AgentOp, Choice, Model, ToolMode};

const FIXED_AGENT: &str = "Select main to change models or thinking level";

const FIXED_TOOLS: &str = "Agent access follows its profile and session mode";

const COMMANDS: &[(&str, &str)] = &[
    ("/help", "Keyboard shortcuts"),
    ("/status", "Session, workspace and connections"),
    ("/stats", "Current or latest completed turn statistics"),
    ("/new", "Start a new session here"),
    ("/resume", "Browse saved sessions"),
    ("/reload", "Reload settings, models & shell environment"),
    ("/queue", "Recall a queued message · Alt+↑ recalls last"),
    ("/model", "Choose provider & model · Ctrl+P cycles"),
    ("/login", "Connect a subscription or API key"),
    ("/logout", "Disconnect a saved provider login"),
    (
        "/usage",
        "Show remote account quota & limits · [provider-id]",
    ),
    ("/mode", "Choose read/edit/full"),
    ("/effort", "Set thinking level · Shift+Tab cycles"),
    ("/agent", "Send a task to a named agent"),
    ("/agents", "Browse agents · Ctrl+X"),
    ("/compact", "Summarize older context · keeps recent turns"),
    ("/tree", "Explore session branches and tools"),
    ("/stop", "Stop an agent and discard queued messages"),
    ("/close", "Archive an agent and keep its history read-only"),
    ("/approve", "Approve an agent's pending request · NAME ID"),
    ("/deny", "Deny an agent's pending request · NAME ID"),
    ("/skill", "Use a skill for this task"),
    ("/skills", "Browse available skills"),
    ("/image", "Attach a local image file"),
    (
        "/draft",
        "Save or load Web text drafts · save TEXT | list | load [INDEX]",
    ),
    ("/thinking", "Toggle thinking text · Ctrl+T"),
    ("/cancel", "Cancel the running task · Esc"),
    ("/detach", "Leave this terminal"),
];

#[derive(Debug, Clone)]
pub(super) struct AuthProviderItem {
    pub id: String,
    pub desc: String,
    pub signed_in: bool,
    pub can_login: bool,
    pub supports_usage: bool,
}

#[derive(Debug)]
pub(super) struct Menu {
    pub index: usize,
    pub dismissed: bool,
    pub models: Vec<Model>,
    pub model_labels: Vec<String>,
    pub providers: Vec<String>,
    pub auth_providers: Vec<AuthProviderItem>,
    pub auth_status_loaded: bool,
    pub skills: Vec<(String, String)>,
    pub agents: Vec<(String, String)>,
    pub live: Vec<(String, String)>,
    pub approvals: Vec<(String, String)>,
    pub hint: String,
}

impl Default for Menu {
    fn default() -> Self {
        Self {
            index: 0,
            dismissed: false,
            models: Vec::new(),
            model_labels: Vec::new(),
            providers: Vec::new(),
            auth_providers: crate::auth::PROVIDERS
                .iter()
                .map(|spec| AuthProviderItem {
                    id: spec.id.to_owned(),
                    desc: spec.name.to_owned(),
                    signed_in: false,
                    can_login: true,
                    supports_usage: false,
                })
                .collect(),
            auth_status_loaded: false,
            skills: Vec::new(),
            agents: Vec::new(),
            live: Vec::new(),
            approvals: Vec::new(),
            hint: String::new(),
        }
    }
}

impl Menu {
    pub fn reset(&mut self) {
        self.index = 0;
        self.dismissed = false;
        self.hint.clear();
    }

    pub fn set_models(&mut self, mut models: Vec<Model>) {
        models.sort_by(|a, b| {
            a.provider
                .to_ascii_lowercase()
                .cmp(&b.provider.to_ascii_lowercase())
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.id.to_ascii_lowercase().cmp(&b.id.to_ascii_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        self.model_labels = models.iter().map(Model::display_label).collect();
        self.models = models;
    }

    pub fn set_auth_providers(&mut self, providers: &[xh_protocol::auth::AuthProviderInfo]) {
        self.auth_providers = providers
            .iter()
            .map(|p| {
                let desc = if p.signed_in {
                    format!(
                        "{} · connected ({})",
                        p.name,
                        super::auth::credential_type_label(p)
                    )
                } else {
                    p.name.clone()
                };
                AuthProviderItem {
                    id: p.id.clone(),
                    desc,
                    signed_in: p.signed_in,
                    can_login: !p.methods.is_empty(),
                    supports_usage: p.signed_in
                        && crate::auth::usage::supports_remote_usage_kind(
                            &p.id,
                            p.credential_kind.as_deref(),
                        ),
                }
            })
            .collect();
        self.auth_providers
            .sort_by_cached_key(|item| item.id.to_ascii_lowercase());
        self.auth_status_loaded = true;
    }

    pub fn mark_auth_signed_in(&mut self, id: &str, signed_in: bool) {
        for item in &mut self.auth_providers {
            if item.id == id {
                item.signed_in = signed_in;
                if !signed_in {
                    item.supports_usage = false;
                }
                let base = item
                    .desc
                    .split(" · connected")
                    .next()
                    .unwrap_or(item.desc.as_str())
                    .to_owned();
                item.desc = if signed_in {
                    format!("{base} · connected")
                } else {
                    base
                };
            }
        }
    }
}

impl State {
    fn is_current_model(&self, model: &Model) -> bool {
        Some(&model.id) == self.model.as_ref()
            && (model.provider.is_empty()
                || self.provider.is_none()
                || self.provider.as_deref() == Some(model.provider.as_str()))
    }
    fn levels(&self) -> &[String] {
        self.menu
            .models
            .iter()
            .find(|m| self.is_current_model(m))
            .map_or(&[], |m| &m.efforts)
    }
    fn entries(&self) -> Vec<(&str, &str)> {
        let text = &self.editor.text;
        if !self.images.is_empty()
            || self.menu.dismissed
            || !text.starts_with('/')
            || text.len() != self.editor.cursor
            || text.contains('\n')
        {
            return vec![];
        }
        let Some((command, pattern)) = text.split_once(' ') else {
            let mut matches: Vec<_> = COMMANDS
                .iter()
                .copied()
                .filter(|(name, _)| name.starts_with(text))
                .collect();
            // An exact /mode must win over the longer /model completion.
            if let Some(index) = matches.iter().position(|(name, _)| *name == text) {
                matches.swap(0, index);
            }
            return matches;
        };
        if command != "/model" && pattern.contains(char::is_whitespace) {
            return vec![];
        }
        let matches = |s: &str| {
            s.get(..pattern.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(pattern))
        };
        match command {
            "/model" | "/effort" | "/mode" | "/login" | "/logout" | "/usage"
                if self.focus.is_some() =>
            {
                vec![]
            }
            "/mode" => ToolMode::CHOICES
                .into_iter()
                .filter(|mode| matches(mode.label()))
                .map(|mode| {
                    let current = self.workspace.as_ref().is_some_and(|ws| ws.mode == mode);
                    let desc = match (mode, current) {
                        (ToolMode::Read, false) => "Read, search and list files",
                        (ToolMode::Edit, false) => "Read, search, edit and write files",
                        (ToolMode::Full, false) => {
                            "All file tools, shell and configured MCP servers"
                        }
                        _ => "current",
                    };
                    (mode.label(), desc)
                })
                .collect(),
            "/model" => {
                let tokens: Vec<String> = pattern
                    .split_whitespace()
                    .map(str::to_ascii_lowercase)
                    .collect();
                self.menu
                    .models
                    .iter()
                    .enumerate()
                    .filter(|(idx, m)| {
                        if tokens.is_empty() {
                            return true;
                        }
                        let label = self
                            .menu
                            .model_labels
                            .get(*idx)
                            .map(String::as_str)
                            .unwrap_or(m.id.as_str())
                            .to_ascii_lowercase();
                        tokens.iter().all(|tok| label.contains(tok))
                    })
                    .map(|(idx, m)| {
                        let label = self
                            .menu
                            .model_labels
                            .get(idx)
                            .map(String::as_str)
                            .unwrap_or(m.id.as_str());
                        (
                            label,
                            if self.is_current_model(m) {
                                "current"
                            } else {
                                ""
                            },
                        )
                    })
                    .collect()
            }
            "/effort" => self
                .levels()
                .iter()
                .filter(|s| matches(s))
                .map(|s| {
                    (
                        s.as_str(),
                        if Some(s) == self.effort.as_ref() {
                            "current"
                        } else {
                            ""
                        },
                    )
                })
                .collect(),
            "/login" => [
                ("account", "Sign in with an account (subscription / OAuth)"),
                ("api", "Sign in with an API key"),
            ]
            .into_iter()
            .filter(|(id, _)| matches(id))
            .chain(
                self.menu
                    .auth_providers
                    .iter()
                    .filter(|item| item.can_login && matches(&item.id))
                    .map(|item| (item.id.as_str(), item.desc.as_str())),
            )
            .collect(),
            "/logout" => self
                .menu
                .auth_providers
                .iter()
                .filter(|item| self.menu.auth_status_loaded && item.signed_in && matches(&item.id))
                .map(|item| (item.id.as_str(), item.desc.as_str()))
                .collect(),
            "/usage" => self
                .menu
                .auth_providers
                .iter()
                .filter(|item| {
                    self.menu.auth_status_loaded && item.supports_usage && matches(&item.id)
                })
                .map(|item| (item.id.as_str(), item.desc.as_str()))
                .collect(),
            "/approve" | "/deny" => self
                .menu
                .approvals
                .iter()
                .filter(|(name, _)| matches(name))
                .map(|(name, desc)| (name.as_str(), desc.as_str()))
                .collect(),
            "/agent" | "/skill" | "/stop" | "/close" => {
                let active = self.menu.live.iter().filter(|_| command != "/skill");
                let list = match command {
                    "/skill" => self.menu.skills.as_slice(),
                    "/agent" => self.menu.agents.as_slice(),
                    _ => &[],
                };
                active
                    .chain(list.iter().filter(|(name, _)| {
                        command == "/skill" || !self.menu.live.iter().any(|(n, _)| n == name)
                    }))
                    .filter(|(name, _)| matches(name))
                    .map(|(name, desc)| (name.as_str(), desc.as_str()))
                    .collect()
            }
            _ => vec![],
        }
    }
    pub fn menu_lines(&self, width: usize, max: usize) -> Vec<Line> {
        let items = self.entries();
        if items.is_empty() || max == 0 {
            return vec![];
        }
        let selected = self.menu.index.min(items.len() - 1);
        let page = max.min(6);
        let start = selected
            .saturating_sub(page / 2)
            .min(items.len().saturating_sub(page));
        let mut lines = Vec::new();
        for (i, (name, desc)) in items.iter().enumerate().skip(start).take(page) {
            let active = i == selected;
            let mut row = Line::new(
                if active { Tone::Selected } else { Tone::Muted },
                truncate_line(&format!(" {} ", if active { "›" } else { " " }), width),
            );
            row.push(
                if active {
                    Tone::SelectedText
                } else {
                    Tone::Text
                },
                &truncate_line(name, width.saturating_sub(row.width())),
            );
            if !desc.is_empty() {
                let pad = 16usize.saturating_sub(row.width()).max(2);
                if width > row.width() + pad + 3 {
                    row.push(
                        if active { Tone::Selected } else { Tone::Text },
                        &" ".repeat(pad),
                    );
                    row.push(
                        if active { Tone::Selected } else { Tone::Muted },
                        &truncate_line(&sanitize_inline(desc), width - row.width()),
                    );
                }
            }
            if active {
                row.fill(Tone::Selected, width);
            }
            lines.push(row);
        }
        lines
    }
    pub fn move_menu(&mut self, down: bool) -> bool {
        let len = self.entries().len();
        if len == 0 {
            return false;
        }
        self.menu.index = (self.menu.index + if down { 1 } else { len - 1 }) % len;
        true
    }
    pub fn dismiss_menu(&mut self, active: bool) -> bool {
        // Informational hints alone must not consume a task interruption.
        if self.entries().is_empty() && (active || self.menu.hint.is_empty()) {
            return false;
        }
        self.menu.reset();
        self.menu.dismissed = true;
        true
    }
    pub fn accept_menu(&mut self, enter: bool) -> Option<Action> {
        let items = self.entries();
        let &(name, _) = items.get(self.menu.index).or_else(|| items.first())?;
        let (command, insert) = match self.editor.text.split_once(' ') {
            Some((cmd @ ("/approve" | "/deny"), _)) if !enter => {
                // Complete the exact pending request, but submit only on Enter.
                // If it expires before then, approval_command rejects the old ID.
                let request = self
                    .roster
                    .iter()
                    .find(|agent| agent.name == name)?
                    .approval
                    .as_ref()?;
                (cmd, format!("{cmd} {name} {}", request.id))
            }
            Some((cmd, _)) => (cmd, format!("{cmd} {name}")),
            None => (name, name.to_owned()),
        };
        if command == "/mode" && self.focus.is_some() {
            self.menu.reset();
            self.editor.clear();
            return Some(self.hint(FIXED_TOOLS));
        }
        let mode_command = command == "/mode";
        let model_command = command == "/model";
        let needs_task = matches!(command, "/agent" | "/skill");
        let approval_arg = matches!(command, "/approve" | "/deny") && !insert.contains(' ');
        let needs_arg = matches!(command, "/effort" | "/model" | "/mode" | "/stop" | "/close")
            && !insert.contains(' ');
        let fill = needs_task || needs_arg || approval_arg && !enter;
        let text = if fill { format!("{insert} ") } else { insert };
        self.menu.reset();
        self.editor.restore(text);
        if mode_command && fill {
            self.menu.index = ToolMode::CHOICES
                .iter()
                .position(|mode| self.workspace.as_ref().is_some_and(|ws| ws.mode == *mode))
                .unwrap_or(0);
        } else if model_command && fill {
            self.menu.index = self
                .menu
                .models
                .iter()
                .position(|m| self.is_current_model(m))
                .unwrap_or(0);
        }
        if enter && !fill {
            return self.submit();
        }
        if !fill {
            self.menu.dismissed = true;
        }
        if self.entries().is_empty() && fill && self.editor.text.split_whitespace().count() == 1 {
            self.menu.hint = "No matching entries · type a name or press Esc".into();
        }
        Some(Action::Redraw)
    }
    pub fn next_model(&mut self) -> Action {
        if self.focus.is_some() {
            return self.hint(FIXED_AGENT);
        }
        if self.menu.models.is_empty() || (self.model.is_some() && self.menu.models.len() == 1) {
            return self.hint("No other model available");
        }
        let index = self
            .menu
            .models
            .iter()
            .position(|m| self.is_current_model(m))
            .map_or(0, |i| (i + 1) % self.menu.models.len());
        self.choose_model(&self.menu.models[index])
    }
    fn choose_model(&self, model: &Model) -> Action {
        // The service resolves unsupported or absent levels from the model's default.
        let effort = self.effort.clone().filter(|s| model.efforts.contains(s));
        let provider = if model.provider.is_empty() {
            self.provider.clone()
        } else {
            Some(model.provider.clone())
        };
        Action::Select(Choice {
            provider,
            model: model.id.clone(),
            effort,
        })
    }
    fn resolve_model_arg<'a>(&'a self, arg: &str) -> Result<&'a Model, &'static str> {
        let trimmed = arg.trim();
        // 1. Exact `[<provider-id>] <model-id>` format
        if let Some(rest) = trimmed.strip_prefix('[')
            && let Some((prov, model_id)) = rest.split_once(']')
        {
            let prov = prov.trim();
            let model_id = model_id.trim();
            if let Some(m) = self
                .menu
                .models
                .iter()
                .find(|m| m.provider == prov && m.id == model_id)
            {
                return Ok(m);
            }
            return Err("Unknown model · use /model");
        }
        // 2. `<provider-id> <model-id>` two-token form
        if let Some((prov, model_id)) = trimmed.split_once(char::is_whitespace) {
            let prov = prov.trim();
            let model_id = model_id.trim();
            if let Some(m) = self
                .menu
                .models
                .iter()
                .find(|m| m.provider == prov && m.id == model_id)
            {
                return Ok(m);
            }
            return Err("Unknown model · use /model");
        }
        // 3. Bare `<model-id>`: prefer active provider, otherwise accept if unique across providers.
        if let Some(active) = self.provider.as_deref()
            && let Some(m) = self
                .menu
                .models
                .iter()
                .find(|m| m.provider == active && m.id == trimmed)
        {
            return Ok(m);
        }
        let mut matches = self.menu.models.iter().filter(|m| m.id == trimmed);
        match (matches.next(), matches.next()) {
            (Some(m), None) => Ok(m),
            (Some(_), Some(_)) => Err("Ambiguous model · use /model [<provider-id>] <model-id>"),
            (None, _) => Err("Unknown model · use /model"),
        }
    }
    pub fn next_level(&mut self) -> Action {
        if self.focus.is_some() {
            return self.hint(FIXED_AGENT);
        }
        let levels = self.levels();
        if levels.is_empty() || (levels.len() == 1 && self.effort.as_ref() == levels.first()) {
            return self.hint("No other thinking level available");
        }
        let index = levels
            .iter()
            .position(|s| Some(s) == self.effort.as_ref())
            .map_or(0, |i| (i + 1) % levels.len());
        Action::Select(Choice {
            provider: self.provider.clone(),
            model: self.model.clone().unwrap(),
            effort: Some(levels[index].clone()),
        })
    }
    fn image_path(&self, arg: &str) -> Result<std::path::PathBuf, String> {
        if self.focus.is_some() {
            return Err("Images are not supported in agent view".into());
        }
        if arg.is_empty() {
            return Err("Usage: /image PATH".into());
        }
        let path = std::path::Path::new(arg);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            let base = self
                .workspace
                .as_ref()
                .map(|ws| ws.root.as_path())
                .or(self.directory.as_deref())
                .ok_or_else(|| "Session directory unavailable".to_string())?;
            base.join(path)
        };
        Ok(path)
    }
    pub fn hint(&mut self, text: &str) -> Action {
        self.menu.hint = text.to_owned();
        Action::Redraw
    }
    fn approval_command(&mut self, command: &str, text: &str, arg: &str) -> Action {
        let mut parts = arg.split_whitespace();
        let name = parts.next();
        let id = parts.next();
        let extra = parts.next();
        let Some(name) = name else {
            self.editor.restore(format!("{command} "));
            return if self.menu.approvals.is_empty() {
                self.hint("No pending approvals")
            } else {
                Action::Redraw
            };
        };
        let Some(agent) = self.roster.iter().find(|agent| agent.name == name) else {
            self.editor.restore(text.to_owned());
            return self.hint(&format!("Agent {name} has no pending approval request"));
        };
        if agents::is_archived(agent) {
            self.editor.restore(text.to_owned());
            return self.hint(agents::ARCHIVED_READ_ONLY);
        }
        let Some(approval) = agent.approval.as_ref() else {
            self.editor.restore(text.to_owned());
            return self.hint(&format!("Agent {name} has no pending approval request"));
        };
        let approval_id = approval.id.clone();
        let details = agents::approval_hint(agent).unwrap_or_default();
        if extra.is_some() {
            self.editor.restore(text.to_owned());
            return self.hint(&format!("Usage: {command} NAME ID"));
        }
        let Some(id) = id else {
            self.editor.restore(format!("{command} {name} "));
            return self.hint(&format!("Approval ID required · {details}"));
        };
        if id != approval_id {
            self.editor.restore(text.to_owned());
            return self.hint(&format!(
                "Approval ID does not match current request · {details}"
            ));
        }
        Action::Agents(if command == "/approve" {
            AgentOp::Approve {
                name: name.to_owned(),
                id: id.to_owned(),
            }
        } else {
            AgentOp::Deny {
                name: name.to_owned(),
                id: id.to_owned(),
            }
        })
    }
    pub fn slash(&mut self, text: String) -> Action {
        let (command, arg) = text.trim().split_once(' ').unwrap_or((text.trim(), ""));
        let arg = arg.trim();
        const SHORTCUTS: &str =
            "Ctrl+P model · Shift+Tab level · Ctrl+T thinking · Ctrl+O details · Ctrl+D detach";
        let command = if command == "/tools" && !arg.eq_ignore_ascii_case("details") {
            "/mode"
        } else {
            command
        };
        match command {
            "/model" | "/effort" if self.focus.is_some() => self.hint(FIXED_AGENT),
            "/login" | "/logout" if self.focus.is_some() => {
                self.hint("Select main to manage provider logins")
            }
            "/usage" if self.focus.is_some() => self.hint("Select main to inspect provider usage"),
            "/usage" if arg.is_empty() => Action::Usage(None),
            "/usage" if arg.split_whitespace().count() > 1 => {
                self.editor.restore(text);
                self.hint("Usage: /usage [PROVIDER]")
            }
            "/usage" => Action::Usage(Some(arg.to_owned())),
            "/login" if arg.is_empty() => Action::Login(None),
            "/login" if arg.split_whitespace().count() > 1 => {
                self.editor.restore(text);
                self.hint("Usage: /login [account | api | PROVIDER]")
            }
            "/login" => Action::Login(Some(arg.to_owned())),
            "/logout" if arg.is_empty() => Action::Logout(None),
            "/logout" if arg.split_whitespace().count() > 1 => {
                self.editor.restore(text);
                self.hint("Usage: /logout [PROVIDER]")
            }
            "/logout" => Action::Logout(Some(arg.to_owned())),
            "/help" => self.hint(SHORTCUTS),
            "/thinking" => self.toggle_detail(true),
            "/tools" if arg.eq_ignore_ascii_case("details") => self.toggle_detail(false),
            "/mode" if self.focus.is_some() => self.hint(FIXED_TOOLS),
            "/new" if arg.is_empty() => Action::New,
            "/new" => {
                self.editor.restore(text);
                self.hint("Use /new without arguments")
            }
            "/resume" => Action::Resume,
            "/reload" if self.focus.is_some() => {
                self.editor.restore(text);
                self.hint("Select main to reload settings")
            }
            "/reload" if !arg.is_empty() => {
                self.editor.restore(text);
                self.hint("Use /reload without arguments")
            }
            "/reload" => Action::Reload,
            "/image" => {
                self.editor.restore(text.clone());
                match self.image_path(arg) {
                    Ok(path) => Action::PasteImage(crate::clipboard::Source::File(path)),
                    Err(message) => self.hint(&message),
                }
            }
            "/draft" if self.focus.is_some() => self.hint("Select main to manage drafts"),
            "/draft" => match parse_draft_command(&text) {
                Ok(command) => {
                    self.pending_draft = Some(command);
                    Action::Redraw
                }
                Err(message) => {
                    self.editor.restore(text);
                    self.hint(&message)
                }
            },
            "/queue" => self.open_queue(),
            "/status" => {
                self.show_status = true;
                Action::Redraw
            }
            "/stats" if self.session_running => Action::Stats,
            "/stats" => {
                let message = self
                    .last_stats
                    .clone()
                    .unwrap_or_else(|| "No completed turn statistics yet".into());
                self.hint(&message)
            }
            "/stop" | "/close" if !arg.is_empty() => {
                if self.archived_target(arg) {
                    self.editor.restore(text);
                    return self.hint(agents::ARCHIVED_READ_ONLY);
                }
                Action::Agents(if command == "/stop" {
                    AgentOp::Stop(arg.to_owned())
                } else {
                    AgentOp::Close(arg.to_owned())
                })
            }
            "/agents" => self.open_agents(),
            "/approve" | "/deny" if arg.is_empty() => {
                self.editor.restore(format!("{command} "));
                if self.entries().is_empty() {
                    self.hint("No pending approvals")
                } else {
                    Action::Redraw
                }
            }
            "/approve" | "/deny" => self.approval_command(command, &text, arg),
            "/compact" if self.focus.is_some() => self.hint("Select main to compact the session"),
            "/compact" if !arg.is_empty() => {
                self.editor.restore(text);
                self.hint("Use /compact without arguments")
            }
            "/compact" => Action::Compact,
            "/tree" if self.focus.is_some() => self.hint("Select main to browse the session tree"),
            "/tree" => Action::Tree,
            "/skills" | "/effort" | "/model" | "/mode" | "/stop" | "/close" if arg.is_empty() => {
                let key = match command {
                    "/skills" => "/skill",
                    other => other,
                };
                self.editor.restore(format!("{key} "));
                if command == "/model" {
                    self.menu.index = self
                        .menu
                        .models
                        .iter()
                        .position(|m| self.is_current_model(m))
                        .unwrap_or(0);
                }
                if self.entries().is_empty() {
                    self.hint("No matching entries")
                } else {
                    Action::Redraw
                }
            }
            "/model" => match self.resolve_model_arg(arg) {
                Ok(m) => self.choose_model(m),
                Err(msg) => {
                    self.editor.restore(text);
                    self.hint(msg)
                }
            },
            "/mode" => match ToolMode::parse_label(arg) {
                Some(mode) => Action::SetTools(mode),
                None => {
                    self.editor.restore(text);
                    self.hint("Unknown mode · use /mode read|edit|full")
                }
            },
            "/effort" => {
                if self.levels().iter().any(|s| s == arg) {
                    Action::Select(Choice {
                        provider: self.provider.clone(),
                        model: self.model.clone().unwrap(),
                        effort: Some(arg.to_owned()),
                    })
                } else {
                    self.hint("Unsupported thinking level · use /effort")
                }
            }
            "/agent"
                if arg
                    .split_whitespace()
                    .next()
                    .is_some_and(|name| self.archived_target(name)) =>
            {
                self.editor.restore(text);
                self.hint(agents::ARCHIVED_READ_ONLY)
            }
            _ => Action::Submit(text),
        }
    }
}
