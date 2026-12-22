//! Agent list opened by Ctrl+X, Down on an empty composer, and `/agents`.
//! Pure UI over live `AgentInfo` rows: `selected()` is the agent to show
//! (`None` is main) and `page()` is the open list. Up/Down preview, Up on
//! the first row closes, Enter keeps, Ctrl+X/Ctrl+C/Esc return to origin,
//! Esc clears a search first, and `close()` keeps the selection.
use super::{Line, Tone, ctrl_char, plain_key, sanitize_inline, text_key, truncate_line};
use crate::protocol::{AgentApproval, AgentInfo, AgentPhase, Snapshot, ToolStatus};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};

use unicode_width::UnicodeWidthStr;

const AGENT_COLORS: u8 = 6;
const COLUMN_GAP: usize = 2;
const BRANCH_WIDTH: usize = 3;
const MAX_NAME_WIDTH: usize = 22;
const MAX_STATE_WIDTH: usize = 24;
const MAX_MODEL_WIDTH: usize = 26;
const MAX_PROFILE_WIDTH: usize = 16;
const MIN_TITLE_WIDTH: usize = 14;
const PAGE_STEP: usize = 10;
pub(super) const MAX_MENU_HEIGHT: usize = 13;

const HINTS: [&str; 5] = [
    "↑↓ preview   Enter switch   Esc back",
    "↑↓ preview  Enter switch  Esc back",
    "↑↓ preview  Enter  Esc back",
    "Enter switch  Esc back",
    "Esc back",
];
const SEARCH_HINTS: [&str; 5] = [
    "↑↓ preview   Enter switch   Esc clear",
    "↑↓ preview  Enter switch  Esc clear",
    "↑↓ preview  Enter  Esc clear",
    "Enter switch  Esc clear",
    "Esc clear",
];

/// Main conversation facts shown above the subagent rows.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Main<'a> {
    pub task: Option<&'a str>,
    pub running: bool,
    pub queued: usize,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub provider: Option<&'a str>,
}

pub(super) fn now_ms() -> u64 {
    crate::store::feed::now_ms().unwrap_or_default()
}

/// The main row's task: the turn currently running, else the latest prompt.
pub(super) fn main_task(session: &Snapshot) -> Option<&str> {
    session
        .running()
        .or_else(|| session.turns.last())
        .and_then(|turn| turn.prompt.lines().next())
        .map(str::trim)
        .filter(|task| !task.is_empty())
}

fn alive(t: &Option<String>, all: &[AgentInfo]) -> bool {
    t.is_none() || all.iter().any(|a| t.as_ref() == Some(&a.name))
}

#[derive(Clone, Debug, Default)]
pub(super) struct Agents {
    open: bool,
    current: Option<String>,
    origin: Option<Option<String>>,
    query: String,
}

impl Agents {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }
    pub(super) fn selected(&self) -> Option<String> {
        self.current.clone()
    }
    pub(super) fn open(&mut self, all: &[AgentInfo], current: Option<&str>) {
        self.open = true;
        self.query.clear();
        self.current = current.map(str::to_owned);
        self.origin = Some(self.current.clone());
        self.refresh(all);
    }
    pub(super) fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.origin = None;
    }
    /// Keeps the highlight on its agent while rows change; a vanished
    /// highlight falls back to the first row, or main when search hides all.
    pub(super) fn refresh(&mut self, all: &[AgentInfo]) {
        self.origin = self.origin.take().filter(|origin| alive(origin, all));
        let rows = self.rows(all);
        if !alive(&self.current, all) || (!rows.is_empty() && self.position(&rows).is_none()) {
            self.current = rows.first().copied().flatten().map(|a| a.name.clone());
        }
    }
    pub(super) fn key(&mut self, key: KeyEvent, all: &[AgentInfo]) -> bool {
        if !self.open || key.kind == KeyEventKind::Release {
            return false;
        }
        self.refresh(all);
        let plain = plain_key(key);
        match key.code {
            KeyCode::Up | KeyCode::Down if plain => self.step(key.code == KeyCode::Down, all),
            KeyCode::PageUp | KeyCode::PageDown if plain => {
                self.page_step(key.code == KeyCode::PageDown, all)
            }
            KeyCode::Enter if plain => self.close(),
            KeyCode::Esc if plain && self.query.is_empty() => self.back(all),
            KeyCode::Esc if plain => self.edit(all, String::clear),
            KeyCode::Char(_) if ctrl_char(key, 'x') || ctrl_char(key, 'c') => self.back(all),
            KeyCode::Char(_) if ctrl_char(key, 'u') => self.edit(all, String::clear),
            KeyCode::Backspace | KeyCode::Delete if plain => self.edit(all, String::pop),
            KeyCode::Char(c) if text_key(key) && !c.is_control() && self.query.len() < 256 => {
                self.edit(all, |q| q.push(c))
            }
            _ => {}
        }
        true
    }
    fn edit<T>(&mut self, all: &[AgentInfo], change: impl FnOnce(&mut String) -> T) {
        change(&mut self.query);
        self.refresh(all);
    }
    fn step(&mut self, down: bool, all: &[AgentInfo]) {
        let rows = self.rows(all);
        let Some(at) = self.position(&rows) else {
            return;
        };
        if !down && at == 0 {
            return self.close();
        }
        let to = if down { at + 1 } else { at - 1 }.min(rows.len() - 1);
        self.current = rows[to].map(|a| a.name.clone());
    }
    fn page_step(&mut self, down: bool, all: &[AgentInfo]) {
        let rows = self.rows(all);
        let Some(at) = self.position(&rows) else {
            return;
        };
        let to = if down {
            (at + PAGE_STEP).min(rows.len().saturating_sub(1))
        } else {
            at.saturating_sub(PAGE_STEP)
        };
        if to != at {
            self.current = rows[to].map(|a| a.name.clone());
        }
    }
    fn back(&mut self, all: &[AgentInfo]) {
        let origin = self.origin.take().filter(|origin| alive(origin, all));
        self.close();
        self.current = origin.unwrap_or(self.current.take());
    }
    fn rows<'a>(&self, all: &'a [AgentInfo]) -> Vec<Option<&'a AgentInfo>> {
        let q = self.query.to_lowercase();
        let hit = |s: &str| q.is_empty() || s.to_lowercase().contains(&q);
        std::iter::once(None)
            .chain(all.iter().filter(|a| a.running).map(Some))
            .chain(all.iter().filter(|a| !a.running).map(Some))
            .filter(|r| match r {
                None => hit("main"),
                Some(a) => {
                    hit(&a.name)
                        || hit(&a.profile)
                        || a.task.as_deref().is_some_and(&hit)
                        || a.approval.as_ref().is_some_and(|approval| {
                            hit(&approval.id) || hit(&approval.tool) || hit(&approval.summary)
                        })
                }
            })
            .collect()
    }
    fn position(&self, rows: &[Option<&AgentInfo>]) -> Option<usize> {
        let name = self.current.as_deref();
        rows.iter()
            .position(|r| r.map_or(name.is_none(), |a| name == Some(a.name.as_str())))
    }
    pub(super) fn page(
        &mut self,
        all: &[AgentInfo],
        main: Main<'_>,
        width: usize,
        height: usize,
        now_ms: u64,
    ) -> Vec<Line> {
        if !self.open || width == 0 || height == 0 {
            return Vec::new();
        }
        self.refresh(all);
        let rows = self.rows(all);
        let heading = height >= 3;
        let blank = height >= 4;
        let hint = height >= 2;
        let chrome = usize::from(heading) + usize::from(blank) + usize::from(hint);
        let body = height - chrome;
        let mut lines = Vec::with_capacity(height);
        if heading {
            let mut head = Line::new(
                Tone::Bold,
                truncate_line(&format!("Agents {}", rows.len()), width),
            );
            if !self.query.is_empty() && head.width() < width {
                let query = sanitize_inline(&self.query);
                let remaining = width - head.width();
                let suffix = truncate_line(&format!("  / {query}"), remaining);
                head.push(Tone::Muted, &suffix);
            }
            lines.push(head);
            if blank {
                lines.push(Line::default());
            }
        }
        let selected = self.position(&rows);
        let data: Vec<RowData> = rows
            .iter()
            .map(|row| RowData::new(*row, &main, now_ms))
            .collect();
        if rows.is_empty() {
            lines.push(Line::new(
                Tone::Muted,
                truncate_line("No matching agents", width),
            ));
        } else {
            let start = selected.map_or(0, |at| {
                at.saturating_sub(body / 2)
                    .min(rows.len().saturating_sub(body))
            });
            let columns = Columns::of(&data, width);
            for (at, row) in data.iter().enumerate().skip(start).take(body) {
                lines.push(render_row(
                    row,
                    at,
                    &data,
                    selected == Some(at),
                    columns,
                    width,
                ));
            }
        }
        lines.resize_with(height.saturating_sub(usize::from(hint)), Line::default);
        if hint {
            let approval = selected
                .and_then(|at| rows.get(at).copied().flatten())
                .and_then(approval_hint);
            let (tone, text) = match approval {
                Some(text) => (Tone::Warning, truncate_line(&text, width)),
                None => {
                    let variants = if self.query.is_empty() {
                        &HINTS
                    } else {
                        &SEARCH_HINTS
                    };
                    let hint = variants
                        .iter()
                        .copied()
                        .find(|hint| hint.width() <= width)
                        .unwrap_or(variants[variants.len() - 1]);
                    (Tone::Muted, truncate_line(hint, width))
                }
            };
            lines.push(Line::new(tone, text));
        }
        debug_assert_eq!(lines.len(), height);
        lines
    }
}

struct RowData {
    child: bool,
    name: String,
    task: String,
    state: String,
    state_tone: Tone,
    model: String,
    profile: String,
}

impl RowData {
    fn new(agent: Option<&AgentInfo>, main: &Main<'_>, now_ms: u64) -> Self {
        match agent {
            None => Self {
                child: false,
                name: "main".into(),
                task: main.task.map(sanitize_inline).unwrap_or_default(),
                state: state_label(main.running, main.queued, None, now_ms),
                state_tone: state_tone(main.running, main.queued),
                model: model_label(main.model, main.effort),
                profile: String::new(),
            },
            Some(agent) => {
                let profile = if agent.profile.is_empty()
                    || agent.profile == crate::tools::DEFAULT_AGENT_PROFILE
                {
                    String::new()
                } else {
                    sanitize_inline(&agent.profile)
                };
                Self {
                    child: true,
                    name: sanitize_inline(&agent.name),
                    task: agent
                        .task
                        .as_deref()
                        .map(sanitize_inline)
                        .unwrap_or_default(),
                    state: state_text(agent, now_ms),
                    state_tone: state_tone_for(agent),
                    model: {
                        let (model, effort) = model_effort(Some(agent));
                        model_label_with(provider_prefix(agent, main.provider), model, effort)
                    },
                    profile,
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Columns {
    marker: usize,
    name: usize,
    task: usize,
    state: usize,
    model: usize,
    profile: usize,
}

impl Columns {
    fn of(rows: &[RowData], width: usize) -> Self {
        let (mut name, mut task, mut state, mut model, mut profile) = (0, 0, 0, 0, 0);
        for row in rows {
            let branch = if row.child { BRANCH_WIDTH } else { 0 };
            name = name.max(branch + row.name.width());
            task = task.max(row.task.width());
            state = state.max(row.state.width());
            model = model.max(row.model.width());
            profile = profile.max(row.profile.width());
        }
        name = name.min(MAX_NAME_WIDTH);
        state = state.min(MAX_STATE_WIDTH);
        model = model.min(MAX_MODEL_WIDTH);
        profile = profile.min(MAX_PROFILE_WIDTH);
        let marker = if width >= 2 { 2 } else { 1 };
        let gap = COLUMN_GAP;
        let fixed = name + gap + gap + state;
        let room = width.saturating_sub(1).saturating_sub(marker + fixed);
        let title_floor = task.min(MIN_TITLE_WIDTH);
        let mut profile_room = if profile > 0 { gap + profile } else { 0 };
        let mut model_room = if model > 0 { gap + model } else { 0 };
        if room < title_floor + profile_room + model_room {
            profile = 0;
            profile_room = 0;
        }
        if room < title_floor + profile_room + model_room {
            model = 0;
            model_room = 0;
        }
        let task = if task == 0 {
            0
        } else {
            room.saturating_sub(profile_room + model_room)
        };
        Self {
            marker,
            name,
            task,
            state,
            model,
            profile,
        }
    }
    fn title_start(self) -> usize {
        self.marker + self.name + COLUMN_GAP
    }
    fn state_start(self) -> usize {
        self.title_start()
            + if self.task > 0 {
                COLUMN_GAP + self.task
            } else {
                0
            }
    }
    fn model_start(self) -> usize {
        self.state_start() + self.state + COLUMN_GAP
    }
    fn profile_start(self) -> usize {
        self.model_start()
            + if self.model > 0 {
                COLUMN_GAP + self.model
            } else {
                0
            }
    }
}

fn push_cell(line: &mut Line, start: usize, tone: Tone, text: &str, width: usize, pad: Tone) {
    if width == 0 {
        return;
    }
    if line.width() < start {
        line.push(pad, &" ".repeat(start - line.width()));
    }
    if !text.is_empty() && line.width() <= start {
        line.push(tone, &truncate_line(text, width));
    }
}

fn render_row(
    row: &RowData,
    index: usize,
    rows: &[RowData],
    selected: bool,
    columns: Columns,
    width: usize,
) -> Line {
    let pad = if selected {
        Tone::SelectedText
    } else {
        Tone::Text
    };
    let mut line = Line::default();
    let marker = match (selected, columns.marker) {
        (true, 2) => "› ",
        (false, 2) => "  ",
        (true, _) => "›",
        (false, _) => " ",
    };
    line.push(
        if selected {
            Tone::SelectedText
        } else {
            Tone::Text
        },
        marker,
    );
    let name_tone = if selected {
        Tone::SelectedText
    } else {
        agent_tone(&row.name)
    };
    if row.child {
        let last = !rows[index + 1..].iter().any(|row| row.child);
        let branch = if last { "└─ " } else { "├─ " };
        let branch_tone = if selected {
            Tone::SelectedText
        } else {
            Tone::Muted
        };
        if columns.name >= BRANCH_WIDTH {
            line.push(branch_tone, branch);
            push_cell(
                &mut line,
                columns.marker + BRANCH_WIDTH,
                name_tone,
                &row.name,
                columns.name - BRANCH_WIDTH,
                pad,
            );
        } else {
            line.push(branch_tone, &truncate_line(branch, columns.name));
        }
    } else {
        push_cell(
            &mut line,
            columns.marker,
            name_tone,
            &row.name,
            columns.name,
            pad,
        );
    }
    let muted = if selected {
        Tone::SelectedText
    } else {
        Tone::Muted
    };
    push_cell(
        &mut line,
        columns.title_start(),
        muted,
        &row.task,
        columns.task,
        pad,
    );
    let state_tone = if selected {
        Tone::SelectedText
    } else {
        row.state_tone
    };
    push_cell(
        &mut line,
        columns.state_start(),
        state_tone,
        &row.state,
        columns.state,
        pad,
    );
    if columns.model > 0 {
        push_cell(
            &mut line,
            columns.model_start(),
            muted,
            &row.model,
            columns.model,
            pad,
        );
    }
    if columns.profile > 0 {
        push_cell(
            &mut line,
            columns.profile_start(),
            muted,
            &row.profile,
            columns.profile,
            pad,
        );
    }
    if line.width() > width {
        let marker = match (selected, width >= 2) {
            (true, true) => "› ",
            (true, false) => "›",
            (false, true) => "  ",
            (false, false) => " ",
        };
        let rest = line.text.strip_prefix(marker).unwrap_or(&line.text);
        let clipped = format!("{marker}{}", truncate_line(rest, width - marker.width()));
        line = Line::new(
            if selected {
                Tone::SelectedText
            } else {
                Tone::Text
            },
            clipped,
        );
    }
    if selected {
        line.fill(Tone::Selected, width);
    }
    line
}

fn agent_tone(name: &str) -> Tone {
    if name.is_empty() {
        return Tone::Text;
    }
    let mut hash: u32 = 0x811c_9dc5;
    for byte in name.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    Tone::Agent((hash % u32::from(AGENT_COLORS)) as u8)
}

fn compact_model(model: &str) -> String {
    let bare = model.rsplit('/').next().unwrap_or(model);
    sanitize_inline(bare)
}

fn provider_prefix<'a>(agent: &'a AgentInfo, active: Option<&str>) -> Option<&'a str> {
    let provider = agent
        .provider
        .as_deref()
        .filter(|provider| !provider.is_empty())?;
    (active != Some(provider)).then_some(provider)
}

/// New rows carry their own model and effort; old rows without either stay unknown.
pub(super) fn model_effort(agent: Option<&AgentInfo>) -> (Option<&str>, Option<&str>) {
    let Some(agent) = agent else {
        return (None, None);
    };
    (
        agent.model.as_deref().filter(|model| !model.is_empty()),
        agent.effort.as_deref().filter(|effort| !effort.is_empty()),
    )
}

fn model_label_with(provider: Option<&str>, model: Option<&str>, effort: Option<&str>) -> String {
    let mut label = match model.filter(|model| !model.is_empty()) {
        Some(model) => match provider.filter(|provider| !provider.is_empty()) {
            Some(provider) => format!("{}/{}", sanitize_inline(provider), compact_model(model)),
            None => compact_model(model),
        },
        None => "unknown".into(),
    };
    if let Some(effort) = effort.filter(|effort| !effort.is_empty()) {
        label.push(' ');
        label.push_str(&sanitize_inline(effort));
    }
    label
}

fn model_label(model: Option<&str>, effort: Option<&str>) -> String {
    model_label_with(None, model, effort)
}

pub(super) fn agent_model(agent: Option<&AgentInfo>, active: Option<&str>) -> String {
    let (model, _) = model_effort(agent);
    let provider = agent
        .and_then(|agent| provider_prefix(agent, active))
        .map(sanitize_inline);
    match (provider, model) {
        (Some(provider), Some(model)) => format!("{provider}/{}", sanitize_inline(model)),
        (Some(provider), None) => format!("{provider}/unknown"),
        (None, Some(model)) => sanitize_inline(model),
        (None, None) => "unknown".into(),
    }
}

pub(super) fn elapsed_label(started_at_ms: u64, now_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(started_at_ms) / 1000;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m{}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{}m", seconds / 3600, seconds % 3600 / 60)
    }
}

fn state_label(running: bool, queued: usize, started_at_ms: Option<u64>, now_ms: u64) -> String {
    if running {
        let mut label = String::from("working");
        if let Some(started) = started_at_ms.filter(|&started| started <= now_ms) {
            label.push(' ');
            label.push_str(&elapsed_label(started, now_ms));
        }
        if queued > 0 {
            label.push_str(&format!(" · {queued} waiting"));
        }
        label
    } else if queued > 0 {
        format!("waiting · {queued}")
    } else {
        "idle".into()
    }
}

pub(super) fn state_text(agent: &AgentInfo, now_ms: u64) -> String {
    let progress = agent.progress.as_ref();
    let phase = progress.map(|p| p.phase);
    let approval = agent.approval.is_some()
        || phase == Some(AgentPhase::WaitingForApproval)
        || matches!(
            agent.state.as_deref(),
            Some("waiting_for_approval" | "needs_approval" | "needs approval")
        );
    if approval {
        return "needs approval".into();
    }
    let needs_reply = agent.running
        && (phase == Some(AgentPhase::WaitingForReply)
            || matches!(
                agent.state.as_deref(),
                Some("waiting_for_reply" | "needs_reply" | "needs reply")
            ));
    if needs_reply {
        let mut label = String::from("needs reply");
        if let Some(reason) = progress
            .and_then(|p| p.waiting_reason.as_deref())
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
        {
            label.push_str(" · ");
            label.push_str(&sanitize_inline(reason));
        }
        return label;
    }
    let state = agent
        .state
        .as_deref()
        .map(str::trim)
        .filter(|state| !state.is_empty());
    let custom = match state {
        Some("running") | None => None,
        Some("queued") => Some("queued".to_owned()),
        Some("completed" | "idle") => Some("idle".to_owned()),
        Some("cancelled") => Some("cancelled".to_owned()),
        Some("interrupted") => Some("interrupted".to_owned()),
        Some(other) => Some(sanitize_inline(&other.replace('_', " "))),
    };
    let has_custom = custom.is_some();
    let mut label = match custom {
        Some(label) => label,
        None => state_label(agent.running, agent.queued, agent.started_at_ms, now_ms),
    };
    if agent.running {
        if has_custom && agent.queued > 0 {
            label.push_str(&format!(" · {} waiting", agent.queued));
        }
        if let Some(progress) = progress
            && progress.phase == AgentPhase::RunningTool
            && let Some(tool) = progress
                .current_tool
                .as_ref()
                .filter(|tool| tool.status == ToolStatus::Running)
        {
            let name = sanitize_inline(&tool.name);
            if !name.is_empty() {
                label.push_str(" · ");
                label.push_str(&name);
                if !name.eq_ignore_ascii_case("shell")
                    && let Some(elapsed) = tool_elapsed(progress, now_ms)
                {
                    label.push(' ');
                    label.push_str(&elapsed);
                }
            }
        }
    }
    label
}

fn tool_elapsed(progress: &crate::protocol::AgentProgress, now_ms: u64) -> Option<String> {
    if let Some(started) = progress
        .tool_started_at_ms
        .filter(|&started| started <= now_ms)
    {
        return Some(elapsed_label(started, now_ms));
    }
    progress
        .tool_elapsed_ms
        .map(|elapsed| elapsed_label(0, elapsed))
}

fn state_tone(running: bool, queued: usize) -> Tone {
    if running {
        Tone::Working
    } else if queued > 0 {
        Tone::Warning
    } else {
        Tone::Muted
    }
}

fn state_tone_for(agent: &AgentInfo) -> Tone {
    let phase = agent.progress.as_ref().map(|p| p.phase);
    let approval = agent.approval.is_some()
        || phase == Some(AgentPhase::WaitingForApproval)
        || matches!(
            agent.state.as_deref(),
            Some("waiting_for_approval" | "needs_approval" | "needs approval")
        );
    let needs_reply = agent.running
        && (phase == Some(AgentPhase::WaitingForReply)
            || matches!(
                agent.state.as_deref(),
                Some("waiting_for_reply" | "needs_reply" | "needs reply")
            ));
    if approval || needs_reply {
        Tone::Warning
    } else {
        state_tone(agent.running, agent.queued)
    }
}

fn approval_desc(approval: &AgentApproval) -> String {
    let mut desc = format!(
        "tool {} · id {}",
        sanitize_inline(&approval.tool),
        sanitize_inline(&approval.id)
    );
    let summary = sanitize_inline(&approval.summary);
    if !summary.is_empty() {
        desc.push_str(" · ");
        desc.push_str(&summary);
    }
    desc
}

pub(super) fn approval_hint(agent: &AgentInfo) -> Option<String> {
    let approval = agent.approval.as_ref()?;
    let name = sanitize_inline(&agent.name);
    let id = sanitize_inline(&approval.id);
    let tool = sanitize_inline(&approval.tool);
    let summary = sanitize_inline(&approval.summary);
    let mut text = format!("Approval request ID {id} · {name} · tool {tool}");
    if !summary.is_empty() {
        text.push_str(" · ");
        text.push_str(&summary);
    }
    if approval.user_only {
        text.push_str(" · only you can approve");
    }
    text.push_str(&format!(
        " · /approve {name} {id} or /deny {name} {id} · switch to @{name} (Ctrl+X) to view arguments"
    ));
    Some(text)
}

pub(super) fn approval_entries(agent: &AgentInfo) -> Option<(String, String)> {
    let approval = agent.approval.as_ref()?;
    Some((agent.name.clone(), approval_desc(approval)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::AgentProgress;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    const NOW: u64 = 1_000_000;

    fn agent(name: &str, running: bool, queued: usize) -> AgentInfo {
        AgentInfo {
            name: name.into(),
            profile: "default".into(),
            running,
            queued,
            ..AgentInfo::default()
        }
    }
    fn main() -> Main<'static> {
        Main {
            task: Some("Fix the login bug"),
            running: false,
            queued: 0,
            model: Some("group/example-2"),
            effort: Some("low"),
            provider: None,
        }
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn text(
        list: &mut Agents,
        all: &[AgentInfo],
        main: Main<'_>,
        width: usize,
        height: usize,
    ) -> String {
        list.page(all, main, width, height, NOW)
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn page(
        list: &mut Agents,
        all: &[AgentInfo],
        main: Main<'_>,
        width: usize,
        height: usize,
    ) -> Vec<Line> {
        list.page(all, main, width, height, NOW)
    }

    #[test]
    fn navigates_searches_and_falls_back() {
        let mut all = vec![agent("reviewer", true, 1), agent("tester", false, 0)];
        let mut list = Agents::default();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        list.open(&all, Some("reviewer"));
        for (k, want) in [
            (key(KeyCode::Down), Some("tester")),
            (key(KeyCode::Down), Some("tester")),
            (key(KeyCode::Up), Some("reviewer")),
            (key(KeyCode::Up), None),
        ] {
            list.key(k, &all);
            assert_eq!(list.selected().as_deref(), want);
        }
        list.key(key(KeyCode::Up), &all);
        assert!(!list.is_open());
        list.open(&all, None);
        list.key(key(KeyCode::Down), &all);
        list.key(key(KeyCode::Enter), &all);
        assert!(!list.is_open() && list.selected().as_deref() == Some("reviewer"));
        for close in [key(KeyCode::Esc), ctrl('x'), ctrl('c')] {
            list.open(&all, Some("reviewer"));
            list.key(key(KeyCode::Down), &all);
            list.key(close, &all);
            assert!(!list.is_open() && list.selected().as_deref() == Some("reviewer"));
        }
        list.open(&all, Some("reviewer"));
        for c in "TEST".chars() {
            list.key(key(KeyCode::Char(c)), &all);
        }
        assert_eq!(list.selected().as_deref(), Some("tester"));
        let page = text(&mut list, &all, main(), 80, 10);
        assert!(page.contains("Agents 1") && page.contains("tester") && page.contains("Esc clear"));
        assert!(!page.contains("reviewer"));
        for c in "zzz".chars() {
            list.key(key(KeyCode::Char(c)), &all);
        }
        assert!(text(&mut list, &all, main(), 80, 10).contains("No matching agents"));
        list.key(key(KeyCode::Esc), &all);
        assert!(list.is_open());
        list.key(key(KeyCode::Esc), &all);
        assert!(!list.is_open());
        list.open(&all, Some("reviewer"));
        list.key(key(KeyCode::Char('r')), &all);
        all.retain(|a| a.name != "reviewer");
        list.refresh(&all);
        assert_eq!(list.selected().as_deref(), Some("tester"));
        list.key(ctrl('x'), &all);
        assert!(!list.is_open() && list.selected().as_deref() == Some("tester"));
        all.clear();
        list.open(&all, Some("tester"));
        list.refresh(&all);
        assert_eq!(list.selected(), None);
    }

    #[test]
    fn columns_align_colors_are_stable_and_states_use_progress() {
        let now = NOW;
        let mut reviewer = agent("reviewer", true, 1);
        reviewer.task = Some("Review the parser".into());
        reviewer.profile = "critic".into();
        reviewer.started_at_ms = Some(now - 5_000);
        reviewer.progress = Some(AgentProgress::default());
        let mut tester = agent("tester", true, 0);
        tester.task = Some("Run the auth tests".into());
        tester.profile = "test-runner".into();
        tester.started_at_ms = Some(now - 39_000);
        let docs = agent("docs", false, 0);
        let all = vec![tester, reviewer, docs];
        let main = Main {
            task: Some("Fix the login bug"),
            running: true,
            queued: 1,
            model: Some("group/example-2"),
            effort: Some("low"),
            provider: None,
        };
        let mut list = Agents::default();
        list.open(&all, Some("tester"));
        let mut mixed = all.clone();
        mixed.rotate_right(1);
        let lines = page(&mut list, &mixed, main, 120, 10);
        assert!(lines[3].text.contains("tester") && lines[5].text.contains("docs"));
        assert_eq!(lines.len(), 10);
        assert_eq!(lines[0].text, "Agents 4");
        assert!(lines[1].text.is_empty());
        assert!(lines.iter().any(|line| line.text.starts_with("› ")));
        assert_eq!(lines[9].text, "↑↓ preview   Enter switch   Esc back");
        let joined = lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "main",
            "Fix the login bug",
            "working · 1 waiting",
            "example-2 low",
            "├─ tester",
            "Run the auth tests",
            "working 39s",
            "unknown",
            "test-runner",
            "├─ reviewer",
            "Review the parser",
            "working 5s · 1 waiting",
            "critic",
            "└─ docs",
            "idle",
        ] {
            assert!(joined.contains(expected), "missing {expected:?}:\n{joined}");
        }
        let test_line = lines
            .iter()
            .find(|line| line.text.contains("tester"))
            .unwrap();
        let reviewer_line = lines
            .iter()
            .find(|line| line.text.contains("reviewer"))
            .unwrap();
        assert!(
            test_line
                .runs()
                .iter()
                .any(|(_, tone)| *tone == Tone::Selected || *tone == Tone::SelectedText)
        );
        assert!(
            !test_line
                .runs()
                .iter()
                .any(|(_, tone)| matches!(tone, Tone::Agent(_)))
        );
        assert!(
            reviewer_line
                .runs()
                .iter()
                .any(|(_, tone)| *tone == agent_tone("reviewer"))
        );
        assert_eq!(agent_tone("reviewer"), agent_tone("reviewer"));
        assert_ne!(agent_tone("reviewer"), agent_tone("tester"));

        // Columns are aligned across main and subagent rows.
        let main_line = lines
            .iter()
            .find(|line| line.text.contains("main"))
            .unwrap();
        let column = |line: &Line, needle: &str| {
            let byte = line.text.find(needle).unwrap();
            line.text[..byte].width()
        };
        let task_col = column(test_line, "Run the auth tests");
        assert_eq!(column(main_line, "Fix the login bug"), task_col);
        let state_col = column(test_line, "working 39s");
        assert_eq!(column(reviewer_line, "working 5s"), state_col);
        let model_col = column(test_line, "unknown");
        assert_eq!(column(main_line, "example-2 low"), model_col);
        let profile_col = column(test_line, "test-runner");
        assert_eq!(column(reviewer_line, "critic"), profile_col);
        assert!(!joined.contains("default"));
    }

    #[test]
    fn narrow_widths_degrade_and_clip_without_losing_the_selection() {
        let mut hostile = agent("reviewer\x1b[31m", true, 2);
        hostile.task = Some("中文任务\nsecond line\x1b[0m".into());
        hostile.profile = "review-profile".into();
        let mut tester = agent("tester", false, 0);
        tester.task = Some("Run the auth tests".into());
        tester.profile = "tester-profile".into();
        let all = vec![hostile, tester];
        let main = Main {
            task: Some("Fix the login bug 中文"),
            running: false,
            queued: 0,
            model: Some("group/deepseek-flash"),
            effort: Some("persistent"),
            provider: None,
        };
        let mut list = Agents::default();
        list.open(&all, Some("tester"));
        for width in 1..=45 {
            for height in 1..=8 {
                let lines = page(&mut list, &all, main, width, height);
                assert_eq!(lines.len(), height);
                assert!(
                    lines
                        .iter()
                        .all(|line| line.width() <= width
                            && !line.text.chars().any(char::is_control)),
                    "width {width} height {height}: {:?}",
                    lines.iter().map(|line| &line.text).collect::<Vec<_>>()
                );
                assert!(lines.iter().any(|line| line.text.contains('›')));
            }
        }
        let wide = text(&mut list, &all, main, 120, 12);
        assert!(wide.contains("review-profile"));
        let narrow = text(&mut list, &all, main, 40, 8);
        assert!(!narrow.contains("deepseek-flash"));
        assert!(!narrow.contains("review-profile"));
        assert!(!narrow.contains("tester-profile"));
        assert!(narrow.contains("main"));
    }

    #[test]
    fn pages_scroll_with_selection_and_search_matches_tasks() {
        let all: Vec<_> = (0..14)
            .map(|i| {
                let mut item = agent(&format!("worker{i:02}"), false, 0);
                item.task = Some(format!("task number {i}"));
                item
            })
            .collect();
        let mut list = Agents::default();
        list.open(&all, None);
        let lines = page(&mut list, &all, main(), 80, 8);
        assert!(lines[0].text.starts_with("Agents 15"));
        assert!(lines.iter().any(|line| line.text.contains("main")));
        for _ in 0..14 {
            list.key(key(KeyCode::Down), &all);
        }
        assert_eq!(list.selected().as_deref(), Some("worker13"));
        let lines = page(&mut list, &all, main(), 80, 8);
        let selected = lines.iter().find(|line| line.text.contains('›')).unwrap();
        assert!(selected.text.contains("worker13"), "{selected:?}");
        assert_eq!(
            lines.last().unwrap().text,
            "↑↓ preview   Enter switch   Esc back"
        );
        list.key(key(KeyCode::PageUp), &all);
        assert_eq!(list.selected().as_deref(), Some("worker03"));
        list.key(key(KeyCode::PageDown), &all);
        assert_eq!(list.selected().as_deref(), Some("worker13"));
        for c in "NUMBER 7".chars() {
            list.key(key(KeyCode::Char(c)), &all);
        }
        assert_eq!(list.selected().as_deref(), Some("worker07"));
        let searched = text(&mut list, &all, main(), 80, 8);
        assert!(searched.contains("Agents 1") && searched.contains("Esc clear"));
        assert!(searched.contains("/ NUMBER 7"));
        assert!(!searched.contains("worker06"));
    }

    #[test]
    fn state_and_model_labels_are_compact() {
        assert_eq!(elapsed_label(0, 0), "0s");
        assert_eq!(elapsed_label(0, 39_000), "39s");
        assert_eq!(elapsed_label(0, 123_000), "2m3s");
        assert_eq!(elapsed_label(0, 3_723_000), "1h2m");
        let mut running = agent("reader", true, 0);
        running.started_at_ms = Some(39_000);
        assert_eq!(state_text(&running, 78_000), "working 39s");
        running.started_at_ms = None;
        assert_eq!(state_text(&running, NOW), "working");
        running.queued = 2;
        assert_eq!(state_text(&running, NOW), "working · 2 waiting");
        let mut idle = agent("reader", false, 0);
        assert_eq!(state_text(&idle, NOW), "idle");
        idle.queued = 1;
        assert_eq!(state_text(&idle, NOW), "waiting · 1");
        assert_eq!(compact_model("group/deepseek-flash"), "deepseek-flash");
        assert_eq!(
            model_label(Some("group/example-2"), Some("low")),
            "example-2 low"
        );
        assert_eq!(
            model_label(Some("group/deepseek-flash"), Some("persistent")),
            "deepseek-flash persistent"
        );
        assert_eq!(model_label(None, None), "unknown");
    }

    #[test]
    fn cross_provider_models_are_distinguished() {
        let mut local = agent("local", false, 0);
        local.model = Some("group/example-2".into());
        local.provider = Some("work".into());
        let mut remote = agent("remote", false, 0);
        remote.model = Some("group/example-2".into());
        remote.provider = Some("other".into());
        let all = vec![local, remote];
        let main = Main {
            task: Some("Fix the login bug"),
            running: false,
            queued: 0,
            model: Some("group/example-2"),
            effort: Some("low"),
            provider: Some("work"),
        };
        let mut list = Agents::default();
        list.open(&all, None);
        let page = text(&mut list, &all, main, 120, 10);
        let local_line = page.lines().find(|line| line.contains("local")).unwrap();
        let remote_line = page.lines().find(|line| line.contains("remote")).unwrap();
        assert!(local_line.contains("example-2"), "{local_line}");
        assert!(!local_line.contains("work/example-2"), "{local_line}");
        assert!(remote_line.contains("other/example-2"), "{remote_line}");
        assert_eq!(agent_model(Some(&all[0]), Some("work")), "group/example-2");
        assert_eq!(
            agent_model(Some(&all[1]), Some("work")),
            "other/group/example-2"
        );
        assert_eq!(agent_model(None, Some("work")), "unknown");
    }

    #[test]
    fn actual_model_effort_progress_and_approval_are_rendered() {
        let mut worker = agent("reader", true, 0);
        worker.model = Some("group/example-2".into());
        worker.effort = Some("high".into());
        worker.started_at_ms = Some(NOW - 10_000);
        worker.progress = Some(AgentProgress {
            phase: AgentPhase::RunningTool,
            current_tool: Some(crate::protocol::AgentToolProgress {
                name: "shell".into(),
                status: ToolStatus::Running,
            }),
            tool_started_at_ms: Some(NOW - 2_000),
            tool_elapsed_ms: Some(0),
            ..Default::default()
        });
        assert_eq!(state_text(&worker, NOW), "working 10s · shell");
        let mut command = worker.clone();
        command
            .progress
            .as_mut()
            .unwrap()
            .current_tool
            .as_mut()
            .unwrap()
            .name = "bash".into();
        assert_eq!(state_text(&command, NOW), "working 10s · bash 2s");
        worker.progress = None;
        assert_eq!(state_text(&worker, NOW), "working 10s");
        worker.running = false;
        worker.progress = Some(AgentProgress {
            phase: AgentPhase::WaitingForApproval,
            ..Default::default()
        });
        worker.approval = Some(AgentApproval {
            id: "req-1".into(),
            tool: "shell".into(),
            summary: "Run checks".into(),
            user_only: false,
        });
        assert_eq!(state_text(&worker, NOW), "needs approval");
        let (model, effort) = model_effort(Some(&worker));
        assert_eq!(model_label(model, effort), "example-2 high");

        let legacy = agent("reader", true, 0);
        let (model, effort) = model_effort(Some(&legacy));
        assert_eq!((model, effort), (None, None));
        assert_eq!(model_label(model, effort), "unknown");

        let mut running = agent("reader", true, 2);
        running.state = Some("running".into());
        running.started_at_ms = Some(NOW - 5_000);
        assert_eq!(state_text(&running, NOW), "working 5s · 2 waiting");
        running.state = Some("queued".into());
        assert_eq!(state_text(&running, NOW), "queued · 2 waiting");

        let mut reply = agent("reader", true, 0);
        reply.started_at_ms = Some(NOW - 5_000);
        reply.progress = Some(AgentProgress {
            phase: AgentPhase::WaitingForReply,
            waiting_reason: Some("question".into()),
            ..Default::default()
        });
        assert_eq!(state_text(&reply, NOW), "needs reply · question");

        let mut approval = agent("reviewer", true, 0);
        approval.approval = Some(AgentApproval {
            id: "req-123".into(),
            tool: "shell".into(),
            summary: "Run cargo test".into(),
            user_only: true,
        });
        approval.progress = Some(AgentProgress {
            phase: AgentPhase::WaitingForApproval,
            ..Default::default()
        });
        assert_eq!(state_text(&approval, NOW), "needs approval");
        let hint = approval_hint(&approval).unwrap();
        assert!(
            hint.contains("req-123")
                && hint.contains("shell")
                && hint.contains("Run cargo test")
                && hint.contains("arguments")
        );
        let all = vec![approval];
        let mut list = Agents::default();
        list.open(&all, Some("reviewer"));
        let page = text(&mut list, &all, main(), 220, 8);
        assert!(page.contains("needs approval"));
        assert!(
            page.contains("req-123")
                && page.contains("shell")
                && page.contains("Run cargo test")
                && page.contains("view arguments")
        );
    }
}
