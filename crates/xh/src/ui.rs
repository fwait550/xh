mod agents;
mod chat;
mod compaction;
mod highlight;
mod input;
mod kitty;
mod line;
mod markdown;
mod menu;
mod picker;
mod pictures;
mod queue;
mod selection;
#[cfg_attr(not(unix), allow(dead_code))]
mod terminal_image;
mod text;
mod tool_card;
mod transcript;
mod tree;
#[cfg(windows)]
mod windows;

pub(crate) use picker::{Pick, Picker};

use crate::theme::{Palette, Tone};
use crate::tools::DEFAULT_AGENT_PROFILE;
use line::Line;
use std::io::{self, IsTerminal, Write};
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};

use anyhow::{Context, Result};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers, MouseEventKind,
};
#[cfg(unix)]
use crossterm::event::{
    EnableBracketedPaste, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    self, BeginSynchronizedUpdate, Clear, ClearType, DisableLineWrap, EnableLineWrap,
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
};
use text::{
    draft_rows, layout_draft, next_boundary, paste_boundary, prev_boundary, take_head_chars,
    truncate_line, wrap_plain,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::protocol::{ImageData, MAX_IMAGES, MAX_PROMPT_BYTES, Snapshot, Status, image_label};
use crate::provider::{DisplaySettings, ThinkingDisplay};

const NO_THINKING: &str = "Thinking enabled · no provider thinking text available yet";
const NO_CALLS: &str = "Tool details enabled · no calls available yet";
const PASTE_HINT: &str = "Clipboard unavailable · paste text in the terminal or use /image PATH";
const MAX_INLINE_CHARS: usize = 256;
const LARGE_PASTE_CHARS: usize = 1000;
const LARGE_PASTE_LINES: usize = 10;
const MAX_COMPOSER_LINES: usize = 5;
const SCROLL_STEP: usize = 3;
const EXIT_CONFIRMATION: std::time::Duration = std::time::Duration::from_secs(2);
const ACTIVITY_DOT: &str = "•";
const BLINK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    Submit(String),
    PasteImage(crate::clipboard::Source),
    SubmitWithImages {
        prompt: String,
        images: Vec<ImageData>,
    },
    Enqueue(String),
    EnqueueWithImages {
        prompt: String,
        images: Vec<ImageData>,
    },
    Recall(String),
    New,
    Resume,
    Tree,
    Navigate(u64, String),
    Select(crate::protocol::Choice),
    SetTools(crate::protocol::ToolMode),
    Provider(String),
    Agents(crate::protocol::AgentOp),
    Compact,
    Cancel,
    Stats,
    Detach,
    Redraw,
}

pub(crate) struct Terminal {
    screen: Screen,
    state: State,
    expecting_paste: bool,
    saved: std::collections::HashMap<String, Drafts>,
}

impl Terminal {
    pub(crate) fn enter(display: DisplaySettings) -> Result<Self> {
        let screen = Screen::enter(Palette::detect(&display.theme))?;
        Ok(Self {
            screen,
            state: State::new(display.padding, display.thinking_display),
            expecting_paste: false,
            saved: Default::default(),
        })
    }

    pub(crate) fn draw(
        &mut self,
        snapshot: &Snapshot,
        connected: usize,
        notice: &str,
    ) -> Result<()> {
        let (width, height) = terminal_size();
        let frame = self.state.frame(snapshot, connected, notice, width, height);
        self.screen.draw(frame)
    }

    pub(crate) async fn next_action(
        &mut self,
        main: &Snapshot,
        notice: &mut String,
    ) -> Result<Action> {
        loop {
            let transcript = if self.state.focus.is_some() {
                &self.state.child_view
            } else {
                &self.state.transcript
            };
            let ticking = self.state.compaction.is_active()
                || transcript.ticking()
                || self.state.switcher.is_open()
                    && self.state.roster.iter().any(|agent| agent.running);
            let allow_paste = !self.state.queue.is_open() && !self.state.switcher.is_open();
            let next = tokio::select! {
                result=self.screen.next_event(allow_paste)=>result?,
                _=input::wait_until(self.state.exit_until)=>{
                    self.state.exit_until = None;
                    return Ok(Action::Redraw);
                }
                _=input::wait_until(self.state.clear_compaction_at)=>{
                    self.compaction(crate::protocol::CompactionState::idle());
                    return Ok(Action::Redraw);
                }
                _=tokio::time::sleep(std::time::Duration::from_secs(1)), if ticking=>return Ok(Action::Redraw),
            };
            let Some(next) = next else {
                return Ok(Action::Detach);
            };
            let event = match next {
                input::InputEvent::Selection => {
                    self.state.last_escape = None;
                    if self.state.exit_until.take().is_some() {
                        return Ok(Action::Redraw);
                    }
                    continue;
                }
                input::InputEvent::Clipboard(result) => {
                    if self.screen.input.is_remote() && !std::mem::take(&mut self.expecting_paste) {
                        continue;
                    }
                    self.state.exit_until = None;
                    self.state.last_escape = None;
                    match result {
                        Ok(Some(text)) => Event::Paste(text),
                        Ok(None)
                            if self.state.focus.is_none()
                                && self.state.tree.is_none()
                                && allow_paste =>
                        {
                            return Ok(Action::PasteImage(crate::clipboard::Source::Clipboard));
                        }
                        Ok(None) => return Ok(self.state.hint("No clipboard text available")),
                        Err(e) => return Ok(self.state.hint(&e.to_string())),
                    }
                }
                input::InputEvent::Image(bytes) => {
                    if !std::mem::take(&mut self.expecting_paste)
                        || self.state.tree.is_some()
                        || !allow_paste
                    {
                        continue;
                    }
                    if self.state.focus.is_some() {
                        return Ok(self.state.hint("Images are not supported in agent view"));
                    }
                    return Ok(Action::PasteImage(crate::clipboard::Source::Terminal(
                        bytes,
                    )));
                }
                input::InputEvent::ImageTooLarge => {
                    self.expecting_paste = false;
                    return Ok(self
                        .state
                        .hint("Image exceeds 64 MiB · use a smaller image"));
                }
                input::InputEvent::PasteFailed => {
                    if !std::mem::take(&mut self.expecting_paste) {
                        continue;
                    }

                    return Ok(self.state.hint(PASTE_HINT));
                }
                input::InputEvent::Event(event) => event,
            };
            // Dismiss transient command feedback on input, never on timer ticks.
            if matches!(&event, Event::Paste(_))
                || matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Press)
            {
                notice.clear();
            }
            if allow_paste
                && self.state.tree.is_none()
                && let Event::Key(key) = &event
                && key.kind == KeyEventKind::Press
                && (shifted_ctrl(*key, 'v') || ctrl_char(*key, 'v'))
            {
                self.state.exit_until = None;
                self.state.last_escape = None;
                let prefer_text = shifted_ctrl(*key, 'v');
                if self.state.focus.is_some() && !prefer_text {
                    return Ok(self.state.hint("Images are not supported in agent view"));
                }
                if self.screen.input.is_remote() {
                    self.expecting_paste |= self.screen.begin_paste(prefer_text)?;
                    return Ok(Action::Redraw);
                }
                return Ok(Action::PasteImage(crate::clipboard::Source::Clipboard));
            }
            if matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Press
                && (plain_ctrl_c(*key) || ctrl_char(*key, 'u')))
            {
                self.expecting_paste = false;
            }
            let click = matches!(&event, Event::Mouse(mouse) if matches!(mouse.kind, MouseEventKind::Down(_)));
            if let Some(action) = self.state.input(event, main) {
                if let Some(command) = self.state.pending_draft.take() {
                    self.handle_draft(command, &main.id).await;
                    return Ok(Action::Redraw);
                }
                if click {
                    // Interactive rows remain clickable on repeated presses.
                    self.screen.selection.clear();
                }
                if !matches!(action, Action::Redraw)
                    || self.state.switcher.is_open()
                    || self.state.queue.is_open()
                {
                    self.expecting_paste = false;
                }
                return Ok(action);
            }
        }
    }

    pub(crate) fn switch(&mut self, old: &str, new: &str, created: bool) {
        // Only local drafts and viewport offsets survive a switch. All model,
        // catalog, tool, and agent state comes from the destination subscription.
        let providers = std::mem::take(&mut self.state.menu.providers);
        let provider = self.state.provider.take();
        let generation = self.state.load_generation.wrapping_add(1);
        let mut next = State::new(self.state.padding, self.state.thinking_display);
        next.load_generation = generation;
        let mut state = std::mem::replace(&mut self.state, next);
        self.state.menu.providers = providers;
        self.state.provider = provider;
        self.state.just_created = created;
        state.drafts.insert(
            state.focus,
            (
                state.editor,
                state.images,
                state.scroll_back,
                state.max_scroll,
            ),
        );
        state.drafts.retain(|_, (editor, images, back, _)| {
            !editor.text.is_empty() || !images.is_empty() || *back > 0
        });
        if !state.drafts.is_empty() {
            self.saved.insert(old.into(), state.drafts);
        }
        if let Some(mut drafts) = self.saved.remove(new) {
            if let Some((editor, images, back, max)) = drafts.remove(&None) {
                self.state.editor = editor;
                self.state.images = images;
                self.state.scroll_back = back;
                self.state.max_scroll = max;
            }
            self.state.drafts = drafts;
        }
    }
    pub(crate) fn forget(&mut self, id: &str) {
        self.saved.remove(id);
    }
    pub(crate) fn set_session(
        &mut self,
        model: Option<String>,
        effort: Option<String>,
        models: Vec<crate::protocol::Model>,
        workspace: Option<crate::protocol::Workspace>,
        directory: Option<std::path::PathBuf>,
        views: bool,
    ) {
        if !views {
            self.state.menu.hint =
                "Older service · detach all terminals and restart xh to enable new controls".into();
        }
        self.state.model = model;
        self.state.effort = effort;
        self.state.menu.models = models;
        self.state.workspace = workspace;
        self.state.directory = directory;
    }

    pub(crate) fn set_providers(&mut self, providers: Vec<String>, active: Option<String>) {
        self.state.menu.providers = providers;
        self.state.provider = active.filter(|name| !name.is_empty());
    }
    pub(crate) fn tools_changed(&mut self, workspace: crate::protocol::Workspace) {
        if self.state.focus.is_none() {
            self.state.menu.hint = format!("Mode · {}", workspace.mode.label());
        }
        self.state.workspace = Some(workspace);
        self.state.directory = None;
    }

    pub(crate) fn select(&mut self, choice: &crate::protocol::Choice) {
        self.state.model = Some(choice.model.clone());
        self.state.effort.clone_from(&choice.effort);
        self.state.menu.reset();
    }
    pub(crate) fn show_stats(&mut self, summary: &str) {
        self.state.menu.hint = summary.to_owned();
    }
    pub(crate) fn compaction(&mut self, state: crate::protocol::CompactionState) {
        self.state.clear_compaction_at = (state.phase
            == crate::protocol::CompactionPhase::Completed)
            .then(|| std::time::Instant::now() + std::time::Duration::from_secs(2));
        self.state.compaction = state;
    }
    pub(crate) fn is_compacting(&self) -> bool {
        self.state.compaction.is_active()
    }
    pub(crate) fn open_tree(
        &mut self,
        seq: u64,
        mut nodes: Vec<crate::protocol::Node>,
        active: Option<String>,
    ) {
        self.state.transcript.annotate(&mut nodes);
        self.state.tree = Some(tree::Tree::new(seq, nodes, active.as_deref()));
    }
    pub(crate) fn navigated(&mut self, draft: Option<String>) {
        self.state.scroll_back = 0;
        self.state.menu.reset();
        self.state.invalidate_loads();
        if let Some(text) = draft {
            self.state.editor.restore(text);
            self.state.menu.dismissed = true;
        }
    }
    pub(crate) fn focus(&self) -> Option<String> {
        self.state.focus.clone()
    }
    pub(crate) fn preview(&mut self, snapshot: Snapshot, rows: Vec<crate::detail::Detail>) {
        if self
            .state
            .child
            .as_ref()
            .is_some_and(|child| child.id != snapshot.id)
        {
            self.state.child_requested.clear();
            self.state.child_view.drop_focus_requests();
        }
        self.state.child_view.update(true, rows);
        self.state.child = Some(snapshot);
    }

    pub(crate) fn snapshot_reset(&mut self, main: &Snapshot) {
        self.state.snapshot_reset(main);
    }

    pub(crate) fn take_load(&mut self, main: &Snapshot) -> Option<Load> {
        self.state.take_load(main)
    }

    pub(crate) fn finish_load(
        &mut self,
        load: &Load,
        main: &mut Snapshot,
        reply: crate::protocol::Reply,
    ) {
        self.state.finish_load(load, main, reply);
    }

    pub(crate) fn load_failed(&mut self, load: &Load) {
        self.state.load_failed(load);
    }
    pub(crate) fn agents(&mut self, agents: Vec<crate::protocol::AgentInfo>, parent_waiting: bool) {
        self.state.agents(agents, parent_waiting);
    }
    pub(crate) fn set_catalog(&mut self, catalog: crate::tools::Catalog) {
        let menu = &mut self.state.menu;
        menu.skills = catalog
            .skills
            .into_iter()
            .map(|(n, d)| (n, d.description))
            .collect();
        menu.agents = vec![(DEFAULT_AGENT_PROFILE.into(), "General investigation".into())];
        menu.agents
            .extend(catalog.agents.into_iter().map(|(n, d)| (n, d.description)));
    }

    pub(crate) fn details(&mut self, reset: bool, rows: Vec<crate::detail::Detail>) {
        if reset {
            self.state.main_requested.clear();
            self.state.want_older = false;
        }
        self.state.transcript.update(reset, rows);
        if (self.state.menu.hint == NO_THINKING && self.state.transcript.available(true))
            || (self.state.menu.hint == NO_CALLS && self.state.transcript.available(false))
        {
            self.state.menu.hint.clear();
        }
    }
    pub(crate) fn directory(&self) -> Option<&std::path::Path> {
        self.state.directory.as_deref()
    }
    pub(crate) fn workspace(&self) -> Option<&crate::protocol::Workspace> {
        self.state.workspace.as_ref()
    }
    pub(crate) fn paste_image(
        &mut self,
        file: bool,
        image: ImageData,
        thumbnail: Option<crate::raster::Raster>,
    ) -> Result<()> {
        if file {
            self.state.editor.clear();
        }
        self.state.add_image(image, thumbnail)
    }
    pub(crate) fn recall_check(&self, prompt: &str) -> Result<()> {
        let editor = &self.state.editor;
        anyhow::ensure!(
            sanitize_input(prompt) == prompt,
            "Draft cannot hold this message unchanged"
        );
        anyhow::ensure!(
            prompt.len() + editor.expanded_len() + usize::from(!editor.text.is_empty())
                <= MAX_PROMPT_BYTES,
            "Keep or clear your current draft before recalling this message"
        );
        anyhow::ensure!(
            !prompt.contains("[Image #")
                || (self.state.images.is_empty() && !editor.expanded_text().contains("[Image #")),
            "Send or clear your current images before recalling this message"
        );
        Ok(())
    }
    pub(crate) fn restore_recalled(&mut self, prompt: &str, images: Vec<ImageData>) -> Result<()> {
        self.recall_check(prompt)?;
        let editor = &mut self.state.editor;
        let combined = if editor.text.is_empty() {
            prompt.to_owned()
        } else {
            format!("{prompt}\n{}", editor.expanded_text())
        };
        editor.restore(combined);
        if !images.is_empty() {
            self.state.images = images;
        }
        self.state.menu.reset();
        Ok(())
    }
    pub(crate) fn restore_draft(&mut self, text: String, images: Vec<ImageData>) {
        // The worker prefix is implicit while the worker is focused.
        let text = if images.is_empty()
            && let Some(name) = &self.state.focus
            && let Some(body) = text.strip_prefix(&format!("/agent {name} "))
        {
            body.to_string()
        } else {
            text
        };
        self.state.editor.restore(text);
        self.state.images = images;
    }
    async fn handle_draft(&mut self, command: DraftCommand, session: &str) {
        let text = match &command {
            DraftCommand::Save(text) => Some(text.clone()),
            DraftCommand::List | DraftCommand::Load(_) => None,
        };
        let profile = match crate::transport::Profile::resolve() {
            Ok(profile) => profile,
            Err(error) => {
                self.state.menu.reset();
                self.state.menu.hint = format!("Draft unavailable · {error}");
                return;
            }
        };
        let request = crate::protocol::Request::Draft {
            session: session.to_owned(),
            text,
        };
        let reply = match crate::transport::rpc(&profile, request, false).await {
            Ok(reply) => reply,
            Err(error) => {
                self.state.menu.reset();
                self.state.menu.hint = format!("Draft unavailable · {error}");
                return;
            }
        };
        let crate::protocol::Reply::Drafts { data } = reply else {
            self.state.menu.reset();
            self.state.menu.hint = "Draft unavailable · unexpected server reply".into();
            return;
        };
        match command {
            DraftCommand::Save(_) => {
                self.state.menu.reset();
                self.state.menu.hint = "Draft saved".into();
            }
            DraftCommand::List => {
                let message = match parse_web_drafts(data) {
                    Ok(drafts) => web_drafts_message(&drafts),
                    Err(message) => message,
                };
                self.state.menu.reset();
                self.state.menu.hint = message;
            }
            DraftCommand::Load(index) => {
                let drafts = match parse_web_drafts(data) {
                    Ok(drafts) => drafts,
                    Err(message) => {
                        self.state.menu.reset();
                        self.state.menu.hint = message;
                        return;
                    }
                };
                let selected = match index {
                    Some(index) if (1..=drafts.len()).contains(&index) => index - 1,
                    Some(index) => {
                        self.state.menu.reset();
                        self.state.menu.hint = if drafts.is_empty() {
                            "No saved drafts".into()
                        } else {
                            format!("Draft {index} not found · {} saved", drafts.len())
                        };
                        return;
                    }
                    None if drafts.len() == 1 => 0,
                    None if drafts.is_empty() => {
                        self.state.menu.reset();
                        self.state.menu.hint = "No saved drafts".into();
                        return;
                    }
                    None => {
                        self.state.menu.reset();
                        self.state.menu.hint =
                            format!("{} · Use /draft load INDEX", web_drafts_message(&drafts));
                        return;
                    }
                };
                let message = match load_web_draft(&mut self.state, &drafts[selected], selected + 1)
                {
                    Ok(message) => message,
                    Err(message) => {
                        self.state.menu.reset();
                        message
                    }
                };
                self.state.menu.hint = message;
            }
        }
    }
}

type Drafts = std::collections::HashMap<Option<String>, (Editor, Vec<ImageData>, usize, usize)>;

pub(crate) fn stats_summary(stats: &crate::metrics::Stats) -> String {
    let limit = stats
        .max_requests
        .map(|cap| format!("/{cap}"))
        .unwrap_or_default();
    format!(
        "requests {}{limit} · tools {} · elapsed {}ms",
        stats.requests, stats.tool_calls, stats.elapsed_ms
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DraftCommand {
    List,
    Save(String),
    Load(Option<usize>),
}

fn parse_draft_command(text: &str) -> Result<DraftCommand, String> {
    let usage = "Usage: /draft save TEXT | list | load [INDEX]";
    let text = text.trim_start();
    let Some(after) = text.strip_prefix("/draft") else {
        return Err(usage.into());
    };
    let Some(separator) = after.chars().next().filter(|c| c.is_whitespace()) else {
        return Err(usage.into());
    };
    let after = &after[separator.len_utf8()..];
    if after.is_empty() {
        return Err(usage.into());
    }
    let mut parts = after.splitn(2, char::is_whitespace);
    let subcommand = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("");
    match subcommand {
        "list" if arg.trim().is_empty() => Ok(DraftCommand::List),
        "list" => Err("Use /draft list without arguments".into()),
        "save" if arg.is_empty() => Err("Usage: /draft save TEXT".into()),
        "save" if arg.len() > MAX_PROMPT_BYTES => Err(format!(
            "Draft is too large ({} KiB max)",
            MAX_PROMPT_BYTES / 1024
        )),
        "save" => Ok(DraftCommand::Save(arg.to_owned())),
        "load" if arg.trim().is_empty() => Ok(DraftCommand::Load(None)),
        "load" => match arg.trim().parse::<usize>() {
            Ok(index) if index > 0 => Ok(DraftCommand::Load(Some(index))),
            _ => Err("Usage: /draft load INDEX".into()),
        },
        _ => Err(usage.into()),
    }
}

fn is_draft_command(text: &str) -> bool {
    let text = text.trim_start();
    text.strip_prefix("/draft")
        .is_some_and(|rest| rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace))
}

#[derive(serde::Deserialize)]
struct WebDraft {
    #[serde(default)]
    device: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    revision: u64,
}

#[derive(serde::Deserialize)]
struct WebDrafts {
    #[serde(default)]
    drafts: Vec<WebDraft>,
}

fn parse_web_drafts(data: serde_json::Value) -> Result<Vec<WebDraft>, String> {
    serde_json::from_value::<WebDrafts>(data)
        .map(|reply| reply.drafts)
        .map_err(|_| "Invalid drafts response".into())
}

fn web_draft_device(draft: &WebDraft) -> String {
    let device = sanitize_inline(&draft.device);
    let name = sanitize_inline(&draft.name);
    match (device.is_empty(), name.is_empty()) {
        (true, true) => "unknown".into(),
        (false, true) => device,
        (true, false) => name,
        (false, false) if device == name => device,
        (false, false) => format!("{device}/{name}"),
    }
}

fn web_drafts_message(drafts: &[WebDraft]) -> String {
    if drafts.is_empty() {
        return "No saved drafts".into();
    }
    let entries = drafts
        .iter()
        .enumerate()
        .map(|(index, draft)| {
            let preview = if draft.text.is_empty() {
                "(empty)".to_owned()
            } else {
                truncate_line(&sanitize_inline(&draft.text), 32)
            };
            format!(
                "[{}] {} r{}: {preview}",
                index + 1,
                web_draft_device(draft),
                draft.revision
            )
        })
        .collect::<Vec<_>>()
        .join(" · ");
    format!("Drafts ({}) · {entries}", drafts.len())
}

fn load_web_draft(state: &mut State, draft: &WebDraft, index: usize) -> Result<String, String> {
    if !state.editor.text.is_empty() || !state.images.is_empty() {
        return Err("Draft not loaded · input is not empty".into());
    }
    if sanitize_input(&draft.text).len() > MAX_PROMPT_BYTES {
        return Err(format!(
            "Draft too large for TUI input ({MAX_PROMPT_BYTES} bytes max)"
        ));
    }
    state.editor.restore(draft.text.clone());
    state.menu.reset();
    Ok(format!(
        "Loaded draft {index} from {}",
        web_draft_device(draft)
    ))
}

#[derive(Debug)]
struct State {
    padding: usize,
    thinking_display: ThinkingDisplay,
    editor: Editor,
    images: Vec<ImageData>,
    last_escape: Option<std::time::Instant>,
    exit_until: Option<std::time::Instant>,
    queue: queue::Queue,
    switcher: agents::Agents,
    tree: Option<tree::Tree>,
    roster: Vec<crate::protocol::AgentInfo>,
    parent_waiting: bool,
    approval_hint: String,
    focus: Option<String>,
    drafts: Drafts,
    child: Option<Snapshot>,
    child_view: transcript::Transcript,
    effort: Option<String>,
    menu: menu::Menu,
    transcript: transcript::Transcript,
    show_status: bool,
    session_running: bool,
    last_stats: Option<String>,
    just_created: bool,
    directory: Option<std::path::PathBuf>,
    model: Option<String>,
    provider: Option<String>,
    workspace: Option<crate::protocol::Workspace>,
    compaction: crate::protocol::CompactionState,
    clear_compaction_at: Option<std::time::Instant>,
    scroll_back: usize,
    max_scroll: usize,
    jump_hit: Option<(usize, std::ops::Range<usize>)>,
    page: usize,
    pending_draft: Option<DraftCommand>,
    has_older: bool,
    want_older: bool,
    load_generation: u64,
    load_id: u64,
    inflight_load: Option<u64>,
    main_requested: std::collections::HashSet<String>,
    child_requested: std::collections::HashSet<String>,
}

#[derive(Debug)]
pub(crate) struct Load {
    pub(crate) request: crate::protocol::Request,
    id: u64,
    generation: u64,
}

impl Default for State {
    fn default() -> Self {
        Self::new(crate::provider::DEFAULT_PADDING, ThinkingDisplay::default())
    }
}

impl State {
    fn new(padding: usize, thinking_display: ThinkingDisplay) -> Self {
        Self {
            padding,
            thinking_display,
            editor: Editor::default(),
            images: Vec::new(),
            last_escape: None,
            exit_until: None,
            queue: Default::default(),
            switcher: agents::Agents::default(),
            tree: None,
            roster: vec![],
            parent_waiting: false,
            approval_hint: String::new(),
            focus: None,
            drafts: Default::default(),
            child: None,
            child_view: transcript::Transcript::new(thinking_display),
            effort: None,
            menu: menu::Menu::default(),
            transcript: transcript::Transcript::new(thinking_display),
            show_status: false,
            session_running: false,
            last_stats: None,
            just_created: false,
            directory: None,
            model: None,
            provider: None,
            workspace: None,
            compaction: crate::protocol::CompactionState::idle(),
            clear_compaction_at: None,
            scroll_back: 0,
            max_scroll: 0,
            jump_hit: None,
            page: 1,
            pending_draft: None,
            has_older: false,
            want_older: false,
            load_generation: 0,
            load_id: 0,
            inflight_load: None,
            main_requested: Default::default(),
            child_requested: Default::default(),
        }
    }
}

impl State {
    fn snapshot_reset(&mut self, main: &Snapshot) {
        self.load_generation = self.load_generation.wrapping_add(1);
        self.inflight_load = None;
        self.main_requested.clear();
        self.child_requested.clear();
        self.want_older = false;
        self.has_older = !main.turns.is_empty();
        self.transcript.update(true, Vec::new());
        self.transcript.drop_focus_requests();
        self.child_view.update(true, Vec::new());
        self.child_view.drop_focus_requests();
    }

    fn invalidate_loads(&mut self) {
        self.load_generation = self.load_generation.wrapping_add(1);
        self.inflight_load = None;
        self.main_requested.clear();
        self.child_requested.clear();
        self.want_older = false;
        self.transcript.drop_focus_requests();
        self.child_view.drop_focus_requests();
    }

    fn begin_load(&mut self, request: crate::protocol::Request) -> Option<Load> {
        if self.inflight_load.is_some() {
            return None;
        }
        self.load_id = self.load_id.wrapping_add(1);
        let id = self.load_id;
        self.inflight_load = Some(id);
        Some(Load {
            request,
            id,
            generation: self.load_generation,
        })
    }

    fn take_load(&mut self, main: &Snapshot) -> Option<Load> {
        if self.inflight_load.is_some() {
            return None;
        }
        let child_active = self.focus.is_some();
        let agent = if child_active {
            self.child.as_ref().map(|child| child.id.clone())
        } else {
            None
        };
        let active_turns: &[crate::protocol::Turn] = if child_active {
            self.child
                .as_ref()
                .map_or(&[], |child| child.turns.as_slice())
        } else {
            main.turns.as_slice()
        };
        let focus = if child_active {
            self.child_view
                .take_focus_request(|turn| active_turns.iter().any(|t| t.id == turn))
        } else {
            self.transcript
                .take_focus_request(|turn| active_turns.iter().any(|t| t.id == turn))
        };
        if let Some((turn, kind)) = focus {
            return self.begin_load(crate::protocol::Request::Details {
                session: main.id.clone(),
                agent,
                turns: vec![turn],
                focus: Some(kind),
            });
        }
        if !child_active && self.want_older {
            self.want_older = false;
            if self.has_older
                && let Some(oldest) = main.turns.first()
            {
                return self.begin_load(crate::protocol::Request::History {
                    session: main.id.clone(),
                    before: Some(oldest.id.clone()),
                });
            }
        }
        if child_active && self.child.is_none() {
            return None;
        }
        let missing: Vec<String> = {
            let view = if child_active {
                &self.child_view
            } else {
                &self.transcript
            };
            let requested = if child_active {
                &self.child_requested
            } else {
                &self.main_requested
            };
            active_turns
                .iter()
                .filter(|turn| {
                    turn.status.is_finished()
                        && !requested.contains(&turn.id)
                        && view.turn_needs_details(turn)
                })
                .take(crate::protocol::MAX_TURNS)
                .map(|turn| turn.id.clone())
                .collect()
        };
        if missing.is_empty() {
            return None;
        }
        if child_active {
            self.child_requested.extend(missing.iter().cloned());
        } else {
            self.main_requested.extend(missing.iter().cloned());
        }
        self.begin_load(crate::protocol::Request::Details {
            session: main.id.clone(),
            agent,
            turns: missing,
            focus: None,
        })
    }

    fn finish_load(&mut self, load: &Load, main: &mut Snapshot, reply: crate::protocol::Reply) {
        if self.inflight_load != Some(load.id) {
            return;
        }
        self.inflight_load = None;
        if load.generation != self.load_generation {
            return;
        }
        match (&load.request, reply) {
            (
                crate::protocol::Request::History { session, .. },
                crate::protocol::Reply::History {
                    session: answered,
                    turns,
                },
            ) if session == &main.id && answered == main.id => {
                let mut seen: std::collections::HashSet<String> =
                    main.turns.iter().map(|turn| turn.id.clone()).collect();
                let mut older = Vec::new();
                for turn in turns {
                    if seen.insert(turn.id.clone()) {
                        older.push(turn);
                    }
                }
                let any = !older.is_empty();
                if any {
                    older.append(&mut main.turns);
                    main.turns = older;
                    self.transcript.mark_history();
                }
                self.has_older = any;
                self.want_older = false;
            }
            (
                crate::protocol::Request::Details {
                    session,
                    agent,
                    turns,
                    focus,
                },
                crate::protocol::Reply::Details {
                    session: answered,
                    reset: false,
                    rows,
                },
            ) if session == &main.id && answered == main.id => {
                let requested: std::collections::HashSet<&str> =
                    turns.iter().map(String::as_str).collect();
                if let Some(agent) = agent {
                    let Some(child) = self.child.as_ref() else {
                        return;
                    };
                    if self.focus.is_none() || &child.id != agent {
                        return;
                    }
                    let allowed: std::collections::HashSet<&str> =
                        child.turns.iter().map(|turn| turn.id.as_str()).collect();
                    let rows = rows
                        .into_iter()
                        .filter(|row| {
                            requested.contains(row.turn.as_str())
                                && allowed.contains(row.turn.as_str())
                        })
                        .collect::<Vec<_>>();
                    if focus.is_some() {
                        self.child_view.update_replace(rows);
                    } else {
                        self.child_view.merge_history(&child.turns, rows);
                    }
                    if (self.menu.hint == NO_THINKING && self.child_view.available(true))
                        || (self.menu.hint == NO_CALLS && self.child_view.available(false))
                    {
                        self.menu.hint.clear();
                    }
                } else {
                    let allowed: std::collections::HashSet<&str> =
                        main.turns.iter().map(|turn| turn.id.as_str()).collect();
                    let rows = rows
                        .into_iter()
                        .filter(|row| {
                            requested.contains(row.turn.as_str())
                                && allowed.contains(row.turn.as_str())
                        })
                        .collect::<Vec<_>>();
                    if focus.is_some() {
                        self.transcript.update_replace(rows);
                    } else {
                        self.transcript.merge_history(&main.turns, rows);
                    }
                    if (self.menu.hint == NO_THINKING && self.transcript.available(true))
                        || (self.menu.hint == NO_CALLS && self.transcript.available(false))
                    {
                        self.menu.hint.clear();
                    }
                }
            }
            _ => (),
        }
    }

    fn load_failed(&mut self, load: &Load) {
        if self.inflight_load != Some(load.id) {
            return;
        }
        self.inflight_load = None;
        if matches!(load.request, crate::protocol::Request::History { .. }) {
            self.want_older = false;
        }
    }

    fn record_stats(&mut self, session: &Snapshot) {
        self.session_running = session.running().is_some();
        self.last_stats = session
            .turns
            .iter()
            .rev()
            .find(|turn| turn.status.is_finished() && turn.stats.is_some())
            .and_then(|turn| turn.stats.as_deref())
            .map(stats_summary);
    }
    fn agents(&mut self, agents: Vec<crate::protocol::AgentInfo>, parent_waiting: bool) {
        self.parent_waiting = parent_waiting;
        self.switcher.refresh(&agents);
        let now = agents::now_ms();
        self.menu.live = agents
            .iter()
            .map(|a| {
                let mut label = agents::state_text(a, now);
                if !a.profile.is_empty() && a.profile != DEFAULT_AGENT_PROFILE {
                    label.push_str(" · ");
                    label.push_str(&sanitize_inline(&a.profile));
                }
                (a.name.clone(), label)
            })
            .collect();
        self.menu.approvals = agents.iter().filter_map(agents::approval_entries).collect();
        let pending = agents.iter().filter(|a| a.approval.is_some()).count();
        self.approval_hint = agents
            .iter()
            .find_map(agents::approval_hint)
            .map(|hint| {
                if pending > 1 {
                    format!("{hint} · +{} more", pending - 1)
                } else {
                    hint
                }
            })
            .unwrap_or_default();
        self.roster = agents;
        self.change_focus();
    }
    fn open_agents(&mut self) -> Action {
        self.show_status = false;
        self.menu.reset();
        self.switcher.open(&self.roster, self.focus.as_deref());
        Action::Redraw
    }
    fn change_focus(&mut self) {
        let next = self.switcher.selected();
        if next != self.focus {
            let mut draft = self.drafts.remove(&next).unwrap_or_default();
            std::mem::swap(&mut draft.0, &mut self.editor);
            std::mem::swap(&mut draft.1, &mut self.images);
            std::mem::swap(&mut draft.2, &mut self.scroll_back);
            std::mem::swap(&mut draft.3, &mut self.max_scroll);
            self.drafts
                .insert(std::mem::replace(&mut self.focus, next), draft);
            self.menu.reset();
            self.child = None;
            self.child_view = transcript::Transcript::new(self.thinking_display);
            self.child_requested.clear();
            self.want_older = false;
        }
    }
    fn toggle_detail(&mut self, thinking: bool) -> Action {
        let transcript = if self.focus.is_some() {
            &mut self.child_view
        } else {
            &mut self.transcript
        };
        let shown = transcript.toggle(thinking);
        self.menu.hint.clear();
        if shown && !transcript.available(thinking) {
            self.hint(if thinking { NO_THINKING } else { NO_CALLS })
        } else {
            Action::Redraw
        }
    }
    fn input(&mut self, event: Event, main: &Snapshot) -> Option<Action> {
        if self.tree.is_some() {
            if let Event::Key(key) = &event
                && ctrl_char(*key, 'd')
            {
                if key.kind != KeyEventKind::Press {
                    return None;
                }
                self.tree = None;
                return Some(Action::Detach);
            }
            return match self.tree.as_mut().unwrap().handle(event) {
                None => None,
                Some(tree::Outcome::Redraw) => Some(Action::Redraw),
                Some(tree::Outcome::Close) => {
                    self.tree = None;
                    Some(Action::Redraw)
                }
                Some(tree::Outcome::Select(seq, target)) => {
                    self.tree = None;
                    Some(Action::Navigate(seq, target))
                }
            };
        }
        if let Event::Key(key) = &event
            && plain_ctrl_c(*key)
            && !self.queue.is_open()
            && !self.switcher.is_open()
        {
            if key.kind != KeyEventKind::Press {
                return None;
            }
            self.last_escape = None;
            self.menu.reset();
            self.show_status = false;
            if !self.editor.text.is_empty() || !self.images.is_empty() {
                return Some(self.clear_draft());
            }
            let now = std::time::Instant::now();
            if self.exit_until.is_some_and(|end| now < end) {
                return Some(Action::Detach);
            }
            self.exit_until = Some(now + EXIT_CONFIRMATION);
            return Some(Action::Redraw);
        }
        let dismiss_exit = match &event {
            Event::Key(key) => key.kind != KeyEventKind::Release,
            Event::Paste(_) | Event::Mouse(_) | Event::FocusLost => true,
            _ => false,
        } && self.exit_until.take().is_some();
        let action = match event {
            Event::Key(key) => self.handle_key(key, main),
            Event::Paste(_) | Event::Mouse(_) if self.queue.is_open() => None,
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::Down(crossterm::event::MouseButton::Left)
                    if !self.switcher.is_open() =>
                {
                    let (column, row) = (usize::from(mouse.column), usize::from(mouse.row));
                    if self
                        .jump_hit
                        .as_ref()
                        .is_some_and(|(y, cols)| *y == row && cols.contains(&column))
                    {
                        return self.scroll_down(usize::MAX);
                    }
                    let view = if self.focus.is_some() {
                        &mut self.child_view
                    } else {
                        &mut self.transcript
                    };
                    view.click(column, row).then_some(Action::Redraw)
                }
                MouseEventKind::ScrollUp => self.scroll_up(SCROLL_STEP),
                MouseEventKind::ScrollDown => self.scroll_down(SCROLL_STEP),
                _ => None,
            },
            Event::Paste(text) => {
                self.last_escape = None;
                self.switcher.close();
                self.menu.reset();
                let trimmed = text.trim();
                if trimmed
                    .get(..11)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:image/"))
                {
                    if self.focus.is_some() {
                        return Some(self.hint("Images are not supported in agent view"));
                    }
                    return Some(Action::PasteImage(crate::clipboard::Source::DataUrl(text)));
                }
                if self.editor.paste_text(&text) {
                    self.show_status = false;
                    Some(Action::Redraw)
                } else {
                    None
                }
            }
            Event::Resize(_, _) => Some(Action::Redraw),
            _ => None,
        };
        action.or_else(|| dismiss_exit.then_some(Action::Redraw))
    }

    fn clear_draft(&mut self) -> Action {
        self.show_status = false;
        self.exit_until = None;
        self.editor.clear();
        self.images.clear();
        Action::Redraw
    }

    fn horizontal_padding(&self, width: usize) -> usize {
        self.padding.min(width.saturating_sub(12) / 2)
    }

    fn browse_prompts(&mut self, main: &Snapshot, down: bool) -> Option<Action> {
        let snapshot = if self.focus.is_some() {
            self.child.as_ref()
        } else {
            Some(main)
        };
        let mut prompts = snapshot
            .into_iter()
            .flat_map(|s| &s.turns)
            .flat_map(|turn| {
                std::iter::once((&turn.id, &turn.prompt))
                    .chain(turn.guidance.iter().map(|g| (&g.id, &g.prompt)))
            })
            .filter(|(_, text)| {
                // Completed attachments have no recoverable image bytes.
                !text.trim().is_empty()
                    && !text.contains("[Image #")
                    && text.len() <= MAX_PROMPT_BYTES
            });
        let current = self.editor.history.as_ref().map(|h| &h.id);
        let target = if down {
            current.and_then(|id| {
                prompts
                    .find(|(key, _)| *key == id)
                    .and_then(|_| prompts.next())
            })
        } else {
            prompts.take_while(|(id, _)| Some(*id) != current).last()
        };
        if let Some((id, text)) = target {
            let text = sanitize_input(text);
            if text.len() > MAX_PROMPT_BYTES {
                return None;
            }
            let mut history = self.editor.history.take().unwrap_or_else(|| {
                Box::new(PromptHistory {
                    id: String::new(),
                    draft: std::mem::take(&mut self.editor),
                    images: std::mem::take(&mut self.images),
                })
            });
            history.id.clone_from(id);
            self.editor = Editor {
                text,
                history: Some(history),
                ..Editor::default()
            };
            self.menu.reset();
            return Some(Action::Redraw);
        }
        if !down {
            return None;
        }
        self.restore_history_draft();
        Some(self.open_agents())
    }

    fn restore_history_draft(&mut self) -> bool {
        let Some(history) = self.editor.history.take() else {
            return false;
        };
        self.editor = history.draft;
        self.images = history.images;
        self.menu.reset();
        true
    }

    fn vertical_key(&mut self, main: &Snapshot, down: bool) -> Option<Action> {
        let width = terminal_size().0;
        let width = width - 2 * self.horizontal_padding(width);
        let previous = self.editor.cursor;
        let moved = if down {
            self.editor.move_down(width)
        } else {
            self.editor.move_up(width)
        };
        if !moved {
            let (rows, row, _) = draft_rows(&self.editor.text, previous, width);
            let start = rows[row].start;
            if previous == start {
                return self.browse_prompts(main, down);
            }
            self.editor.cursor = start;
            self.editor.preferred_visual_col = None;
        }
        for index in 0..self.images.len() {
            let label = image_label(index);
            if let Some(start) = self.editor.text.find(&label) {
                let end = start + label.len();
                if start < self.editor.cursor && self.editor.cursor < end {
                    // Jump across an attachment as a unit, just like Left/Right.
                    self.editor.cursor = if down && moved { end } else { start };
                    self.editor
                        .preferred_visual_col
                        .get_or_insert_with(|| draft_rows(&self.editor.text, previous, width).2);
                    break;
                }
            }
        }
        self.editor.snap_cursor_out_of_pasted(
            down && moved,
            draft_rows(&self.editor.text, previous, width).2,
        );
        Some(Action::Redraw)
    }

    fn handle_key(&mut self, key: KeyEvent, main: &Snapshot) -> Option<Action> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let last_escape = self.last_escape.take();
        if self.queue.is_open() {
            if ctrl_char(key, 'd') {
                return Some(Action::Detach);
            }
            return Some(self.queue.key(key));
        }
        if self.switcher.is_open() {
            if ctrl_char(key, 'd') {
                return Some(Action::Detach);
            }
            self.switcher.key(key, &self.roster);
            self.change_focus();
            return Some(Action::Redraw);
        }
        if ctrl_char(key, 'x') {
            return Some(self.open_agents());
        }
        if self.show_status && key.code == KeyCode::Esc && plain_key(key) {
            self.show_status = false;
            return Some(Action::Redraw);
        }
        let ctrl = key.modifiers == KeyModifiers::CONTROL;
        let alt = key.modifiers == KeyModifiers::ALT;
        // Resolve newlines before slash completion, submission and live steering.
        if matches!(key.code, KeyCode::Enter | KeyCode::Char('\r' | '\n'))
            && key.modifiers == KeyModifiers::SHIFT
            || ctrl_char(key, 'j')
            || key.code == KeyCode::Char('\n') && plain_key(key)
        {
            self.show_status = false;
            self.menu.reset();
            return self.editor.insert_text("\n").then_some(Action::Redraw);
        }
        if alt {
            match key.code {
                KeyCode::Up if self.focus.is_none() => {
                    return Some(match self.queue.latest() {
                        Some(id) => Action::Recall(id),
                        None => self.hint("No queued messages"),
                    });
                }
                KeyCode::Enter | KeyCode::Char('\r' | '\n') => {
                    return self.submit().map(|action| match action {
                        Action::Submit(text) => Action::Enqueue(text),
                        Action::SubmitWithImages { prompt, images } => {
                            Action::EnqueueWithImages { prompt, images }
                        }
                        other => other,
                    });
                }
                _ => (),
            }
        }
        match key.code {
            KeyCode::BackTab if key.modifiers == KeyModifiers::SHIFT => {
                return Some(self.next_level());
            }
            KeyCode::Tab if key.modifiers == KeyModifiers::SHIFT => {
                return Some(self.next_level());
            }
            KeyCode::Tab if plain_key(key) => return self.accept_menu(false),
            KeyCode::Up if plain_key(key) && self.move_menu(false) => return Some(Action::Redraw),
            KeyCode::Down if plain_key(key) && self.move_menu(true) => return Some(Action::Redraw),
            KeyCode::Esc => {
                if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
                    return None;
                }
                let active = self.compaction.is_active()
                    || match &self.focus {
                        Some(name) => self
                            .roster
                            .iter()
                            .any(|agent| agent.name == *name && agent.running),
                        None => main.running().is_some(),
                    };
                if self.dismiss_menu(active) || self.restore_history_draft() {
                    return Some(Action::Redraw);
                }
                if active {
                    self.menu.hint.clear();
                    return Some(self.cancel_action());
                }
                if self.focus.is_some() || !self.editor.text.is_empty() {
                    return None;
                }
                if last_escape
                    .is_some_and(|time| time.elapsed() < std::time::Duration::from_millis(500))
                {
                    return Some(Action::Tree);
                }
                self.last_escape = Some(std::time::Instant::now());
                return None;
            }
            KeyCode::Enter if plain_key(key) => {
                if let Some(action) = self.accept_menu(true) {
                    return Some(action);
                }
            }
            KeyCode::Char(_) if text_key(key) => self.menu.reset(),
            KeyCode::Backspace | KeyCode::Delete if plain_key(key) => self.menu.reset(),
            _ => (),
        }
        if ctrl {
            match key.code {
                KeyCode::End => return self.scroll_down(usize::MAX),
                KeyCode::Char('t') => return Some(self.toggle_detail(true)),
                KeyCode::Char('o') => return Some(self.toggle_detail(false)),
                KeyCode::Char('p') => return Some(self.next_model()),
                KeyCode::Char('d') => return Some(Action::Detach),
                KeyCode::Char('u') => {
                    return Some(self.clear_draft());
                }
                KeyCode::Char('a') => {
                    return self.editor.move_home().then_some(Action::Redraw);
                }
                KeyCode::Char('e') => {
                    return self.editor.move_end().then_some(Action::Redraw);
                }
                _ => {}
            }
        }
        if let KeyCode::Char(c) = key.code
            && text_key(key)
            && !c.is_control()
        {
            self.show_status = false;
            return self.editor.insert_char(c).then_some(Action::Redraw);
        }
        if !plain_key(key) {
            return None;
        }
        match key.code {
            KeyCode::Enter => self.submit(),
            KeyCode::Char('\r') => self.submit(),
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Left | KeyCode::Right
                if self.image_key(key.code) =>
            {
                Some(Action::Redraw)
            }
            KeyCode::Backspace => self.editor.backspace().then_some(Action::Redraw),
            KeyCode::Delete => self.editor.delete().then_some(Action::Redraw),
            KeyCode::Left => self.editor.move_left().then_some(Action::Redraw),
            KeyCode::Right => self.editor.move_right().then_some(Action::Redraw),
            KeyCode::Home => self.editor.move_home().then_some(Action::Redraw),
            KeyCode::End => self.editor.move_end().then_some(Action::Redraw),
            KeyCode::Up => self.vertical_key(main, false),
            KeyCode::Down => self.vertical_key(main, true),
            KeyCode::PageUp => {
                let page = self.page.max(1);
                match self.scroll_up(page) {
                    Some(action) => Some(action),
                    None => {
                        if self.focus.is_none()
                            && self.has_older
                            && !self.want_older
                            && !main.turns.is_empty()
                        {
                            self.want_older = true;
                            Some(Action::Redraw)
                        } else {
                            None
                        }
                    }
                }
            }
            KeyCode::PageDown => {
                let page = self.page.max(1);
                self.scroll_down(page)
            }
            _ => None,
        }
    }

    fn cancel_action(&self) -> Action {
        if self.compaction.is_active() {
            return Action::Cancel;
        }
        self.focus.as_ref().map_or(Action::Cancel, |name| {
            Action::Agents(crate::protocol::AgentOp::Stop(name.clone()))
        })
    }
    fn add_image(
        &mut self,
        image: ImageData,
        thumbnail: Option<crate::raster::Raster>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.focus.is_none(),
            "Images are not supported in agent view"
        );
        anyhow::ensure!(
            self.images.len() < MAX_IMAGES,
            "Too many images (limit {MAX_IMAGES})"
        );
        let label = image_label(self.images.len());
        anyhow::ensure!(
            !self.editor.expanded_text().contains(&label),
            "Remove the duplicate {label} before attaching"
        );
        anyhow::ensure!(
            self.editor.expanded_len() + label.len() <= MAX_PROMPT_BYTES,
            "No room for the image placeholder"
        );
        self.editor.insert_text(&label);
        if self.editor.thumbnails.len() == self.images.len() {
            self.editor.thumbnails.push(thumbnail);
        }
        self.images.push(image);
        self.show_status = false;
        self.menu.reset();
        Ok(())
    }
    // Each attachment moves and deletes as one editor token. Ordinary text
    // that happens to look like a label has no effect without an attachment.
    fn image_key(&mut self, key: KeyCode) -> bool {
        let before = matches!(key, KeyCode::Backspace | KeyCode::Left);
        let cursor = self.editor.cursor;
        for i in 0..self.images.len() {
            let label = image_label(i);
            let Some(start) = self.editor.text.find(&label) else {
                continue;
            };
            let end = start + label.len();
            if cursor != if before { end } else { start } {
                continue;
            }
            if matches!(key, KeyCode::Left | KeyCode::Right) {
                self.editor.preferred_visual_col = None;
                self.editor.cursor = if before { start } else { end };
                return true;
            }
            self.editor.replace_text_range(start..end, "");
            self.editor.cursor = start;
            self.editor.preferred_visual_col = None;
            self.editor.limit_hit = false;
            self.images.remove(i);
            if i < self.editor.thumbnails.len() {
                self.editor.thumbnails.remove(i);
            }
            for slot in i..self.images.len() {
                let from = image_label(slot + 1);
                let to = image_label(slot);
                let mut search_from = 0;
                while let Some(rel) = self.editor.text[search_from..].find(&from) {
                    let pos = search_from + rel;
                    self.editor.replace_text_range(pos..pos + from.len(), &to);
                    if self.editor.cursor > pos {
                        self.editor.cursor = self.editor.cursor - from.len() + to.len();
                    }
                    search_from = pos + to.len();
                }
            }
            return true;
        }
        false
    }
    fn submit(&mut self) -> Option<Action> {
        if !self.images.is_empty() {
            let expanded = self.editor.expanded_text();
            if is_draft_command(&expanded) {
                return Some(self.hint("Drafts are text-only · remove images"));
            }
            if !(0..self.images.len()).all(|i| expanded.matches(&image_label(i)).count() == 1) {
                return Some(self.hint("Missing or duplicate image placeholder · Ctrl+U to clear"));
            }
            return Some(Action::SubmitWithImages {
                prompt: self.editor.take(),
                images: std::mem::take(&mut self.images),
            });
        }
        match self.editor.submit()? {
            Action::Cancel => Some(self.cancel_action()),
            Action::Submit(text) if text.trim_start().starts_with('/') => {
                self.menu.reset();
                Some(self.slash(text))
            }
            Action::Submit(text) if self.focus.is_some() => {
                let name = self.focus.as_deref().unwrap();
                let prompt = format!("/agent {name} {text}");
                if prompt.len() > MAX_PROMPT_BYTES {
                    self.editor.restore(text);
                    return Some(self.hint("Agent message is too long"));
                }
                Some(Action::Submit(prompt))
            }
            action => Some(action),
        }
    }

    fn scroll_up(&mut self, amount: usize) -> Option<Action> {
        if self.max_scroll == 0 {
            return None;
        }
        let next = self.scroll_back.saturating_add(amount).min(self.max_scroll);
        if next == self.scroll_back {
            None
        } else {
            self.scroll_back = next;
            Some(Action::Redraw)
        }
    }

    fn scroll_down(&mut self, amount: usize) -> Option<Action> {
        let next = self.scroll_back.saturating_sub(amount);
        if next == self.scroll_back {
            None
        } else {
            self.scroll_back = next;
            Some(Action::Redraw)
        }
    }
}

fn cell_width(g: &str, width: usize) -> usize {
    let cells = g.width();
    if cells > width { 1 } else { cells }
}

fn cursor_in_row(
    text: &str,
    row: &std::ops::Range<usize>,
    desired: usize,
    width: usize,
) -> (usize, usize) {
    let logical_end = row.end == text.len() || text.as_bytes().get(row.end) == Some(&b'\n');
    let limit = if logical_end {
        row.end
    } else {
        text[row.start..row.end]
            .grapheme_indices(true)
            .next_back()
            .map_or(row.start, |(index, _)| row.start + index)
    };
    let mut col = 0;
    let mut cursor = row.start;
    for (index, g) in text[row.start..limit].grapheme_indices(true) {
        let cells = cell_width(g, width);
        if col + cells > desired {
            break;
        }
        col += cells;
        cursor = row.start + index + g.len();
    }
    (cursor, col)
}

#[derive(Debug)]
struct PromptHistory {
    id: String,
    draft: Editor,
    images: Vec<ImageData>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PastedBlock {
    #[cfg_attr(not(test), allow(dead_code))]
    id: usize,
    label: String,
    text: String,
    start: usize,
}

impl PastedBlock {
    fn end(&self) -> usize {
        self.start + self.label.len()
    }
}

#[derive(Debug, Default)]
struct Editor {
    history: Option<Box<PromptHistory>>,
    thumbnails: Vec<Option<crate::raster::Raster>>,
    pasted: Vec<PastedBlock>,
    next_paste_id: usize,
    text: String,
    cursor: usize,
    limit_hit: bool,
    preferred_visual_col: Option<usize>,
}

impl Editor {
    fn is_valid_block(&self, block: &PastedBlock) -> bool {
        self.text.get(block.start..block.end()) == Some(block.label.as_str())
    }

    fn replace_text_range(&mut self, range: std::ops::Range<usize>, replacement: &str) {
        let old_len = range.end - range.start;
        let new_len = replacement.len();
        self.text.replace_range(range.clone(), replacement);
        self.pasted.retain_mut(|block| {
            if block.end() <= range.start {
                true
            } else if block.start >= range.end {
                block.start = block.start - old_len + new_len;
                true
            } else {
                false
            }
        });
    }

    fn expanded_len(&self) -> usize {
        let mut total = self.text.len();
        let mut last_end = 0;
        for block in &self.pasted {
            if block.start >= last_end && self.is_valid_block(block) {
                total = total - block.label.len() + block.text.len();
                last_end = block.end();
            }
        }
        total
    }

    fn expanded_text(&self) -> String {
        if self.pasted.is_empty() {
            return self.text.clone();
        }
        let mut out = String::with_capacity(self.expanded_len());
        let mut cursor = 0;
        for block in &self.pasted {
            if block.start >= cursor && self.is_valid_block(block) {
                out.push_str(&self.text[cursor..block.start]);
                out.push_str(&block.text);
                cursor = block.end();
            }
        }
        out.push_str(&self.text[cursor..]);
        out
    }

    fn snap_cursor_out_of_pasted(&mut self, move_to_end: bool, fallback_col: usize) {
        if let Some(block) = self
            .pasted
            .iter()
            .find(|b| self.is_valid_block(b) && b.start < self.cursor && self.cursor < b.end())
        {
            self.cursor = if move_to_end {
                block.end()
            } else {
                block.start
            };
            self.preferred_visual_col.get_or_insert(fallback_col);
        }
    }

    fn insert_char(&mut self, c: char) -> bool {
        if c.is_control() {
            return false;
        }
        if self.expanded_len() + c.len_utf8() > MAX_PROMPT_BYTES {
            if self.limit_hit {
                return false;
            }
            self.limit_hit = true;
            return true;
        }
        let mut buf = [0u8; 4];
        let encoded = c.encode_utf8(&mut buf);
        self.history = None;
        self.replace_text_range(self.cursor..self.cursor, encoded);
        self.cursor += encoded.len();
        self.limit_hit = false;
        self.preferred_visual_col = None;
        true
    }

    fn insert_text(&mut self, raw: &str) -> bool {
        let clean = sanitize_input(raw);
        if clean.is_empty() {
            return false;
        }
        let end = paste_boundary(&clean, MAX_PROMPT_BYTES.saturating_sub(self.expanded_len()));
        let was_limited = self.limit_hit;
        self.limit_hit = end < clean.len();
        if end > 0 {
            self.replace_text_range(self.cursor..self.cursor, &clean[..end]);
            self.cursor += end;
            self.history = None;
            self.preferred_visual_col = None;
        }
        end > 0 || self.limit_hit != was_limited
    }

    fn paste_text(&mut self, raw: &str) -> bool {
        let clean = sanitize_input(raw);
        if clean.is_empty() {
            return false;
        }
        let end = paste_boundary(&clean, MAX_PROMPT_BYTES.saturating_sub(self.expanded_len()));
        let was_limited = self.limit_hit;
        self.limit_hit = end < clean.len();
        if end == 0 {
            return self.limit_hit != was_limited;
        }
        let slice = &clean[..end];
        let line_count = slice
            .strip_suffix('\n')
            .unwrap_or(slice)
            .split('\n')
            .count();
        let id = self.next_paste_id + 1;
        let noun = if line_count == 1 { "line" } else { "lines" };
        let label = format!("[Pasted text #{id}, {line_count} {noun}]");
        let should_fold = (slice.chars().take(LARGE_PASTE_CHARS + 1).count() > LARGE_PASTE_CHARS
            || line_count > LARGE_PASTE_LINES)
            && slice.len() > label.len();
        if should_fold {
            self.next_paste_id = id;
            let start = self.cursor;
            self.replace_text_range(start..start, &label);
            self.cursor += label.len();
            let pos = self.pasted.partition_point(|block| block.start < start);
            self.pasted.insert(
                pos,
                PastedBlock {
                    id,
                    label,
                    text: slice.to_owned(),
                    start,
                },
            );
        } else {
            self.replace_text_range(self.cursor..self.cursor, slice);
            self.cursor += slice.len();
        }
        self.history = None;
        self.preferred_visual_col = None;
        true
    }

    fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let prev = self
            .pasted
            .iter()
            .find(|b| self.is_valid_block(b) && b.end() == self.cursor)
            .map_or_else(|| prev_boundary(&self.text, self.cursor), |b| b.start);
        self.history = None;
        self.replace_text_range(prev..self.cursor, "");
        self.cursor = prev;
        self.limit_hit = false;
        self.preferred_visual_col = None;
        true
    }

    fn delete(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        let next = self
            .pasted
            .iter()
            .find(|b| self.is_valid_block(b) && b.start == self.cursor)
            .map_or_else(|| next_boundary(&self.text, self.cursor), PastedBlock::end);
        self.history = None;
        self.replace_text_range(self.cursor..next, "");
        self.limit_hit = false;
        self.preferred_visual_col = None;
        true
    }

    fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        if let Some(block) = self
            .pasted
            .iter()
            .find(|b| self.is_valid_block(b) && b.end() == self.cursor)
        {
            self.cursor = block.start;
        } else {
            self.cursor = prev_boundary(&self.text, self.cursor);
        }
        self.preferred_visual_col = None;
        true
    }

    fn move_right(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        if let Some(block) = self
            .pasted
            .iter()
            .find(|b| self.is_valid_block(b) && b.start == self.cursor)
        {
            self.cursor = block.end();
        } else {
            self.cursor = next_boundary(&self.text, self.cursor);
        }
        self.preferred_visual_col = None;
        true
    }

    fn move_home(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = 0;
        self.preferred_visual_col = None;
        true
    }

    fn move_end(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        self.cursor = self.text.len();
        self.preferred_visual_col = None;
        true
    }

    fn move_up(&mut self, width: usize) -> bool {
        self.move_vertical(width, false)
    }

    fn move_down(&mut self, width: usize) -> bool {
        self.move_vertical(width, true)
    }

    fn move_vertical(&mut self, width: usize, down: bool) -> bool {
        let width = width.max(1);
        let (rows, current_row, current_col) = draft_rows(&self.text, self.cursor, width);
        let target_row = if down {
            if current_row + 1 >= rows.len() {
                // The renderer adds a cursor-only row when the last row fills the width.
                if self.cursor != self.text.len()
                    && self.text[rows[current_row].clone()].width() == width
                {
                    self.cursor = self.text.len();
                    self.preferred_visual_col.get_or_insert(current_col);
                    return true;
                }
                return false;
            }
            current_row + 1
        } else {
            if current_row == 0 {
                return false;
            }
            current_row - 1
        };
        let desired = self.preferred_visual_col.unwrap_or(current_col);
        let (cursor, landed) = cursor_in_row(&self.text, &rows[target_row], desired, width);
        self.cursor = cursor;
        self.preferred_visual_col = (landed < desired).then_some(desired);
        self.snap_cursor_out_of_pasted(down, current_col);
        true
    }

    fn submit(&mut self) -> Option<Action> {
        let expanded = self.expanded_text();
        let trimmed = expanded.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed == "/detach" {
            self.clear();
            return Some(Action::Detach);
        }
        if trimmed == "/cancel" {
            self.clear();
            return Some(Action::Cancel);
        }
        self.clear();
        Some(Action::Submit(expanded))
    }

    fn take(&mut self) -> String {
        let text = if self.pasted.is_empty() {
            std::mem::take(&mut self.text)
        } else {
            self.expanded_text()
        };
        self.clear();
        text
    }

    fn clear(&mut self) {
        self.history = None;
        self.thumbnails.clear();
        self.pasted.clear();
        self.next_paste_id = 0;
        self.text.clear();
        self.cursor = 0;
        self.limit_hit = false;
        self.preferred_visual_col = None;
    }

    fn restore(&mut self, text: String) {
        self.history = None;
        self.thumbnails.clear();
        self.pasted.clear();
        self.next_paste_id = 0;
        self.text = sanitize_input(&text);
        self.cursor = self.text.len();
        self.limit_hit = false;
        self.preferred_visual_col = None;
    }
}

fn sanitize_input(raw: &str) -> String {
    raw.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ")
        .chars()
        .filter(|&c| c == '\n' || !c.is_control())
        .collect()
}

struct Signals {
    #[cfg(unix)]
    terminate: Signal,
    #[cfg(unix)]
    hangup: Signal,
    #[cfg(windows)]
    windows: windows::Signals,
}

impl Signals {
    fn new() -> Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            terminate: signal(SignalKind::terminate())?,
            #[cfg(unix)]
            hangup: signal(SignalKind::hangup())?,
            #[cfg(windows)]
            windows: windows::Signals::new()?,
        })
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.terminate.recv() => {}
                _ = self.hangup.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        #[cfg(windows)]
        {
            self.windows.recv().await;
        }
    }
}

struct Screen {
    stdout: io::Stdout,
    input: input::Input,
    previous: Frame,
    selection: selection::Selection,
    deferred: Option<Frame>,
    copies: tokio::task::JoinSet<Option<String>>,
    paste: Option<futures_core::future::BoxFuture<'static, Result<Option<String>>>>,
    animation: tokio::time::Interval,
    dot_visible: bool,
    palette: Palette,
    kitty: Option<kitty::Kitty>,
    signals: Signals,
}

impl Screen {
    fn enter(palette: Palette) -> Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            anyhow::bail!("xh requires an interactive terminal");
        }
        let signals = Signals::new()?;
        let mut animation = tokio::time::interval(BLINK_INTERVAL);
        animation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let input = input::Input::open().context("open terminal input")?;
        terminal::enable_raw_mode().context("enable terminal raw mode")?;
        let kitty = kitty::detect().then(kitty::Kitty::new);
        let mut screen = Self {
            stdout: io::stdout(),
            input,
            previous: Frame::default(),
            selection: selection::Selection::default(),
            deferred: None,
            copies: tokio::task::JoinSet::new(),
            paste: None,
            animation,
            dot_visible: true,
            palette,
            kitty,
            signals,
        };
        #[cfg(unix)]
        crossterm::execute!(
            screen.stdout,
            EnterAlternateScreen,
            DisableLineWrap,
            EnableMouseCapture,
            EnableBracketedPaste,
            // Holding Ctrl+C must not count as two presses on capable terminals.
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            ),
            Hide
        )
        .context("enter terminal screen")?;
        #[cfg(windows)]
        {
            crossterm::execute!(
                screen.stdout,
                EnterAlternateScreen,
                DisableLineWrap,
                EnableMouseCapture,
                Hide
            )
            .context("enter terminal screen")?;
            windows::enable_bracketed_paste(&mut screen.stdout)?;
        }
        Ok(screen)
    }

    async fn next_event(&mut self, allow_paste: bool) -> Result<Option<input::InputEvent>> {
        loop {
            let event = tokio::select! {
                _ = self.animation.tick(), if self.previous.dot.is_some() && !self.selection.pressed() => {
                    self.blink_dot()?;
                    continue;
                }
                _ = self.signals.recv() => return Ok(None),
                result = self.copies.join_next(), if !self.copies.is_empty() => {
                    if let Some(Ok(Some(text))) = result {
                        self.copy_osc52(&text)?;
                    }
                    continue;
                }
                // Finish any copy before starting a queued paste. Keep that read
                // across redraws so subsequent keystrokes cannot overtake it.
                event = async {
                    if let Some(paste) = &mut self.paste {
                        let result = paste.await;
                        self.paste = None;
                        Ok(Some(input::InputEvent::Clipboard(result)))
                    } else {
                        self.input.next().await
                    }
                }, if self.paste.is_none() || self.copies.is_empty() => event?,
            };
            let Some(input::InputEvent::Event(mut event)) = event else {
                return Ok(event);
            };
            if matches!(event, Event::Resize(..)) {
                self.previous = Frame::default();
                self.deferred = None;
                self.selection.clear();
                return Ok(Some(input::InputEvent::Event(event)));
            }
            let before = self.selection.span;
            let action = self.selection.input(&mut event, &self.previous.lines);
            if before != self.selection.span {
                self.paint_selection(before)?;
            }
            if !self.selection.pressed()
                && let Some(frame) = self.deferred.take()
            {
                self.draw(frame)?;
            }
            match action {
                selection::Outcome::Pass if matches!(event, Event::Key(key) if shifted_ctrl(key, 'c')) =>
                {
                    return Ok(Some(input::InputEvent::Selection));
                }
                selection::Outcome::Pass
                    if allow_paste
                        && !self.input.is_remote()
                        && matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press && shifted_ctrl(key, 'v')) =>
                {
                    self.paste = Some(Box::pin(crate::clipboard::read_text()));
                }
                selection::Outcome::Pass => return Ok(Some(input::InputEvent::Event(event))),
                selection::Outcome::Handled => (),
                selection::Outcome::Copy(text) => {
                    if self.input.is_remote() {
                        self.copy_osc52(&text)?;
                    } else {
                        // Drop both outstanding and already completed older writes.
                        self.copies = tokio::task::JoinSet::new();
                        self.copies.spawn(async move {
                            (!crate::clipboard::copy_text(&text).await).then_some(text)
                        });
                    }
                    return Ok(Some(input::InputEvent::Selection));
                }
            }
        }
    }

    fn copy_osc52(&mut self, text: &str) -> Result<()> {
        use base64::prelude::{BASE64_STANDARD, Engine as _};
        write!(
            self.stdout,
            "\x1b]52;c;{}\x07",
            BASE64_STANDARD.encode(text)
        )?;
        self.stdout.flush()?;
        Ok(())
    }

    // Highlight the same byte ranges used for copying. Repaint only changed
    // rows, without rebuilding the transcript or modifying the backing text.
    fn paint_selection(&mut self, before: Option<selection::Span>) -> Result<()> {
        let mut out = Vec::new();
        crossterm::queue!(out, BeginSynchronizedUpdate)?;
        let kitty = self.kitty.is_some();
        for (row, line) in self.previous.lines.iter().enumerate() {
            let old = before.and_then(|span| span.range(row, line));
            let new = self.selection.span.and_then(|span| span.range(row, line));
            if new == old {
                continue;
            }
            crossterm::queue!(out, MoveTo(0, row as u16))?;
            if let Some(range) = new {
                let mut prefix = Line::default();
                prefix.append_range(line, 0..range.start);
                if kitty {
                    prefix.write_kitty(&mut out, &self.palette);
                } else {
                    prefix.write(&mut out, &self.palette);
                }
                out.extend_from_slice(b"\x1b[7m");
                out.extend_from_slice(&line.selection_bytes(range.clone(), kitty));
                out.extend_from_slice(b"\x1b[0m");
                let mut suffix = Line::default();
                suffix.append_range(line, range.end..line.text.len());
                if kitty {
                    suffix.write_kitty(&mut out, &self.palette);
                } else {
                    suffix.write(&mut out, &self.palette);
                }
            } else if kitty {
                line.write_kitty(&mut out, &self.palette);
            } else {
                line.write(&mut out, &self.palette);
            }
        }
        if let Some(kitty) = &mut self.kitty {
            kitty.render(&mut out, &self.previous.lines);
        }
        if let Some((x, y)) = self.previous.cursor {
            crossterm::queue!(out, MoveTo(x, y))?;
        }
        crossterm::queue!(out, EndSynchronizedUpdate)?;
        self.stdout.write_all(&out)?;
        self.stdout.flush()?;
        Ok(())
    }

    fn begin_paste(&mut self, prefer_text: bool) -> Result<bool> {
        if let Some(request) = self.input.begin_paste(prefer_text) {
            self.stdout
                .write_all(request)
                .context("write clipboard request")?;
            self.stdout.flush().context("flush clipboard request")?;
            return Ok(true);
        }
        Ok(false)
    }

    // Silent model calls still animate. Leave the transcript, input and their
    // cached layout untouched, and restore the editor cursor in the same update.
    fn blink_dot(&mut self) -> Result<()> {
        let Some((col, row)) = self.previous.dot else {
            return Ok(());
        };
        if self
            .selection
            .span
            .is_some_and(|span| span.includes(row, col))
        {
            return Ok(());
        }
        self.dot_visible = !self.dot_visible;
        let mut out = Vec::with_capacity(64);
        crossterm::queue!(out, BeginSynchronizedUpdate, MoveTo(col, row))?;
        let cell = if self.dot_visible { ACTIVITY_DOT } else { " " };
        Line::new(Tone::Working, cell).write(&mut out, &self.palette);
        if let Some((x, y)) = self.previous.cursor {
            crossterm::queue!(out, MoveTo(x, y))?;
        }
        crossterm::queue!(out, EndSynchronizedUpdate)?;
        self.stdout.write_all(&out)?;
        self.stdout.flush()?;
        Ok(())
    }

    fn draw(&mut self, frame: Frame) -> Result<()> {
        // Keep the visible rows stable while dragging, even as another
        // terminal streams output. Only retain the latest pending frame.
        if self.selection.pressed() {
            self.deferred = Some(frame);
            return Ok(());
        }
        if self.selection.changed(&self.previous.lines, &frame.lines) {
            let before = self.selection.span;
            self.selection.clear();
            if before.is_some() {
                self.paint_selection(before)?;
            }
        }
        // Queue counts, phase changes and edits can repaint the rule. Only
        // the start of a new activity should restart the blink cycle.
        if frame.dot.is_some() && self.previous.dot.is_none() {
            self.dot_visible = true;
            self.animation.reset();
        }
        let mut out: Vec<u8> = Vec::new();
        crossterm::queue!(out, BeginSynchronizedUpdate)?;
        let kitty = self.kitty.is_some();
        for (row, line) in frame.lines.iter().enumerate() {
            if self.previous.lines.get(row) == Some(line) {
                continue;
            }
            crossterm::queue!(out, MoveTo(0, row as u16), Clear(ClearType::UntilNewLine))?;
            if kitty {
                line.write_kitty(&mut out, &self.palette);
            } else {
                line.write(&mut out, &self.palette);
            }
            if !self.dot_visible
                && let Some((x, y)) = frame.dot
                && row == usize::from(y)
            {
                crossterm::queue!(out, MoveTo(x, y))?;
                out.push(b' ');
            }
        }
        if let Some(kitty) = &mut self.kitty {
            kitty.render(&mut out, &frame.lines);
        }
        match frame.cursor {
            Some((col, row)) => crossterm::queue!(out, MoveTo(col, row), Show)?,
            None => crossterm::queue!(out, Hide)?,
        }
        crossterm::queue!(out, EndSynchronizedUpdate)?;
        self.stdout.write_all(&out).context("write frame")?;
        self.stdout.flush().context("flush frame")?;
        self.previous = frame;
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if let Some(kitty) = &mut self.kitty {
            let mut out = Vec::new();
            kitty.cleanup(&mut out);
            if !out.is_empty() {
                let _ = self.stdout.write_all(&out);
                let _ = self.stdout.flush();
            }
        }
        #[cfg(unix)]
        let _ = crossterm::execute!(self.stdout, PopKeyboardEnhancementFlags);
        let _ = crossterm::execute!(
            self.stdout,
            Show,
            DisableBracketedPaste,
            DisableMouseCapture,
            EnableLineWrap,
            LeaveAlternateScreen
        );
        let _ = self.stdout.flush();
        let _ = terminal::disable_raw_mode();
    }
}

fn plain_key(key: KeyEvent) -> bool {
    key.modifiers.is_empty()
}

fn text_key(key: KeyEvent) -> bool {
    key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT
}

fn ctrl_char(key: KeyEvent, letter: char) -> bool {
    key.code == KeyCode::Char(letter) && key.modifiers == KeyModifiers::CONTROL
}

fn plain_ctrl_c(key: KeyEvent) -> bool {
    ctrl_char(key, 'c')
}

fn shifted_ctrl(key: KeyEvent, letter: char) -> bool {
    // CSI u with an alternate key code can fold Shift into the uppercase letter.
    matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&letter))
        && (key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT)
            || key.modifiers == KeyModifiers::CONTROL
                && matches!(key.code, KeyCode::Char(c) if c.is_ascii_uppercase()))
}

fn terminal_size() -> (usize, usize) {
    match terminal::size() {
        Ok((width, height)) => (usize::from(width.max(1)), usize::from(height.max(1))),
        Err(_) => (80, 24),
    }
}

#[derive(Default)]
struct Frame {
    lines: Vec<Line>,
    dot: Option<(u16, u16)>,
    cursor: Option<(u16, u16)>,
}

fn sanitize_inline(raw: &str) -> String {
    let text: String = raw
        .chars()
        .take(MAX_INLINE_CHARS + 1)
        .filter_map(|c| match c {
            '\n' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    take_head_chars(&text, MAX_INLINE_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Turn;
    use crossterm::event::{KeyEvent, MouseEvent};

    impl State {
        fn handle_event(&mut self, event: Event) -> Option<Action> {
            self.input(event, &snapshot(vec![]))
        }
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn turn(id: &str, prompt: &str, output: &str, status: Status) -> Turn {
        Turn {
            guidance: vec![],
            boundary: None,
            context_tokens: None,
            choice: None,
            max_requests: None,
            stats: None,
            id: id.to_string(),
            prompt: prompt.to_string(),
            output: output.to_string(),
            status,
            steering: false,
            tools: Vec::new(),
            error: None,
        }
    }

    fn snapshot(turns: Vec<Turn>) -> Snapshot {
        Snapshot {
            choice: None,
            id: "sess-1".to_string(),
            title: "demo".to_string(),
            seq: 7,
            turns,
        }
    }

    impl Frame {
        pub(super) fn text(&self) -> String {
            self.lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    fn assert_frame_safe(frame: &Frame, width: usize, height: usize) {
        assert_eq!(frame.lines.len(), height);
        if let Some((col, row)) = frame.dot {
            let line = &frame.lines[usize::from(row)];
            assert_eq!(
                line.text.chars().nth(usize::from(col)),
                ACTIVITY_DOT.chars().next()
            );
        }
        for line in &frame.lines {
            assert!(line.width() <= width, "line {line:?} exceeds width {width}");
            assert!(!line.text.chars().any(|c| c.is_control()), "line {line:?}");
        }
        if let Some((col, row)) = frame.cursor {
            assert!((col as usize) < width);
            assert!((row as usize) < height);
        }
    }

    #[test]
    fn editor_editing_and_unicode_cursor() {
        let mut editor = Editor::default();
        assert!(editor.insert_char('a'));
        assert!(editor.insert_char('你'));
        assert!(editor.insert_char('b'));
        assert_eq!(editor.text, "a你b");
        assert_eq!(editor.cursor, "a你b".len());
        assert!(editor.move_left());
        assert_eq!(editor.cursor, "a你".len());
        assert!(editor.insert_char('X'));
        assert_eq!(editor.text, "a你Xb");
        assert_eq!(editor.cursor, "a你X".len());
        assert!(editor.backspace());
        assert_eq!(editor.text, "a你b");
        assert_eq!(editor.cursor, "a你".len());
        assert!(editor.move_home());
        assert!(!editor.move_left());
        assert!(editor.delete());
        assert_eq!(editor.text, "你b");
        assert!(editor.move_end());
        assert!(!editor.move_right());
        assert!(!editor.delete());
        assert!(editor.move_left());
        assert!(editor.backspace());
        assert_eq!(editor.text, "b");
        assert_eq!(editor.cursor, 0);
        assert!(!editor.backspace());
    }

    #[test]
    fn editor_vertical_movement_keeps_column_across_hard_lines() {
        let mut editor = Editor::default();
        editor.restore("abcdef\nxy\nabcdef".into());
        assert_eq!(editor.cursor, 16);
        assert!(editor.move_up(80));
        assert_eq!(editor.cursor, 9);
        assert_eq!(editor.preferred_visual_col, Some(6));
        assert!(editor.move_up(80));
        assert_eq!(editor.cursor, 6);
        assert_eq!(editor.preferred_visual_col, None);
        assert!(!editor.move_up(80));
        assert_eq!(editor.cursor, 6);

        assert!(editor.move_down(80));
        assert_eq!(editor.cursor, 9);
        assert_eq!(editor.preferred_visual_col, Some(6));
        assert!(editor.move_down(80));
        assert_eq!(editor.cursor, 16);
        assert_eq!(editor.preferred_visual_col, None);
        assert!(!editor.move_down(80));
    }

    #[test]
    fn editor_vertical_movement_handles_unicode_and_snapping() {
        let mut editor = Editor::default();
        editor.restore("你a\nbcd".into());
        editor.cursor = "你".len();
        assert!(editor.move_down(80));
        assert_eq!(editor.cursor, "你a\nbc".len());
        assert!(editor.move_up(80));
        assert_eq!(editor.cursor, "你".len());

        editor.restore("ab\n你好\nabcd".into());
        editor.cursor = 1;
        assert!(editor.move_down(80));
        assert_eq!(editor.cursor, "ab\n".len());
        assert_eq!(editor.preferred_visual_col, Some(1));
        assert!(editor.move_down(80));
        assert_eq!(editor.cursor, "ab\n你好\na".len());
        assert_eq!(editor.preferred_visual_col, None);
        assert!(editor.move_up(80));
        assert_eq!(editor.cursor, "ab\n".len());
        assert!(editor.move_up(80));
        assert_eq!(editor.cursor, 1);

        editor.restore("你好\nabcd".into());
        editor.cursor = "你".len();
        assert!(editor.move_down(80));
        assert_eq!(editor.cursor, "你好\nab".len());
    }

    #[test]
    fn editor_vertical_movement_follows_soft_wrap() {
        let mut editor = Editor::default();
        editor.restore("abcdefghij".into());
        assert!(editor.move_up(4));
        assert_eq!(editor.cursor, 6);
        assert!(editor.move_up(4));
        assert_eq!(editor.cursor, 2);
        assert!(editor.move_down(4));
        assert_eq!(editor.cursor, 6);
        assert!(editor.move_down(4));
        assert_eq!(editor.cursor, 10);
        assert!(!editor.move_down(4));

        editor.restore("one two three".into());
        editor.cursor = 12;
        assert!(editor.move_up(5));
        assert_eq!(editor.cursor, 7);
        assert_eq!(editor.preferred_visual_col, Some(4));
        assert!(editor.move_up(5));
        assert_eq!(editor.cursor, 3);
        assert_eq!(editor.preferred_visual_col, Some(4));
        assert!(editor.move_down(5));
        assert_eq!(editor.cursor, 7);
        assert_eq!(editor.preferred_visual_col, Some(4));
        assert!(editor.move_down(5));
        assert_eq!(editor.cursor, 12);
        assert_eq!(editor.preferred_visual_col, None);
        assert!(editor.move_down(5));
        assert_eq!(editor.cursor, 13);
        assert!(!editor.move_down(5));
        assert!(editor.move_up(5));
        assert_eq!(editor.cursor, 12);
    }

    #[test]
    fn vertical_keys_return_to_full_width_end_and_skip_attachments() {
        let mut editor = Editor::default();
        editor.restore("abcd".into());
        assert!(editor.move_up(4));
        assert_eq!(editor.cursor, 0);
        assert!(editor.move_down(4));
        assert_eq!(editor.cursor, 4);
        let mut state = State::new(0, ThinkingDisplay::default());
        state
            .add_image(
                ImageData::from_bytes(&crate::raster::test_png()).unwrap(),
                None,
            )
            .unwrap();
        state.editor.insert_text("\nabc");
        state.handle_event(key(KeyCode::Up));
        assert_eq!(state.editor.cursor, 0);
        state.handle_event(key(KeyCode::Down));
        assert_eq!(state.editor.cursor, state.editor.text.len());
    }

    #[test]
    fn editor_vertical_movement_preserves_single_line_behavior() {
        let mut editor = Editor::default();
        editor.restore("abc".into());
        assert!(!editor.move_up(80));
        assert!(!editor.move_down(80));
        assert_eq!(editor.cursor, 3);
        editor.cursor = 1;
        assert!(!editor.move_up(80));
        assert!(!editor.move_down(80));
        assert_eq!(editor.cursor, 1);
    }

    #[test]
    fn draft_rows_reuse_layout_and_track_trailing_exact_wrap() {
        for text in [
            "",
            "abc",
            "a\nb",
            "a\n\n",
            "one two three",
            "中文测试。",
            "abcdefghij",
        ] {
            for width in 2..=8 {
                let (rows, _, _) = draft_rows(text, 0, width);
                let actual: Vec<&str> = rows.iter().map(|row| &text[row.clone()]).collect();
                assert_eq!(
                    actual,
                    layout_draft(text, 0, width).lines,
                    "{text:?} {width}"
                );
            }
        }

        let (rows, line, col) = draft_rows("abcd", 4, 4);
        assert_eq!(rows.len(), 2);
        assert_eq!((line, col), (1, 0));
        assert_eq!(rows[1], 4..4);

        let (rows, line, col) = draft_rows("abcdef", 4, 4);
        assert_eq!(rows.len(), 2);
        assert_eq!((line, col), (1, 0));
    }

    #[test]
    fn paste_sanitizes_controls_and_normalizes_newlines() {
        let mut editor = Editor::default();
        assert!(editor.insert_text("hi\r\nthere\x1b[31m!\x07\tend"));
        assert_eq!(editor.text, "hi\nthere[31m!    end");
        assert!(!editor.text.chars().any(|c| c.is_control() && c != '\n'));
        assert_eq!(editor.cursor, editor.text.len());
        assert!(!editor.insert_text("\x1b\x07"));
        assert_eq!(editor.text, "hi\nthere[31m!    end");
    }

    #[test]
    fn paste_at_cursor_and_restore_round_trip() {
        let mut editor = Editor::default();
        editor.insert_text("hello");
        editor.move_home();
        assert!(editor.insert_text("你"));
        assert_eq!(editor.text, "你hello");
        assert_eq!(editor.cursor, "你".len());
        assert!(editor.insert_char('!'));
        assert_eq!(editor.text, "你!hello");

        let mut state = State::default();
        state.editor.restore("hi 你".to_string());
        assert_eq!(state.editor.text, "hi 你");
        assert_eq!(state.editor.cursor, "hi 你".len());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit("hi 你".to_string()))
        );
        assert!(state.editor.text.is_empty());
    }

    #[test]
    fn submit_empty_keeps_draft_and_commands_dispatch() {
        let mut state = State::default();
        assert_eq!(state.handle_event(key(KeyCode::Enter)), None);
        state.editor.restore("   ".to_string());
        assert_eq!(state.handle_event(key(KeyCode::Enter)), None);
        assert_eq!(state.editor.text, "   ");

        for ch in "hello".chars() {
            assert_eq!(
                state.handle_event(key(KeyCode::Char(ch))),
                Some(Action::Redraw)
            );
        }
        state.editor.clear();
        state.editor.restore("hello".to_string());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit("hello".to_string()))
        );
        assert!(state.editor.text.is_empty());

        state.editor.restore(" /cancel ".to_string());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Cancel)
        );
        assert!(state.editor.text.is_empty());

        state.editor.restore("/detach".to_string());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Detach)
        );
        assert!(state.editor.text.is_empty());
    }

    #[test]
    fn escape_cancels_active_work_without_arming_the_idle_tree_shortcut() {
        let mut state = State::default();
        let active = snapshot(vec![turn("id", "run", "", Status::Running)]);
        let idle = snapshot(vec![turn("id", "run", "", Status::Cancelled)]);
        let esc = || key(KeyCode::Esc);
        assert_eq!(state.input(esc(), &idle), None);
        assert_eq!(state.input(esc(), &active), Some(Action::Cancel));
        assert!(state.last_escape.is_none());
        assert_eq!(state.input(esc(), &idle), None);
        assert_eq!(state.input(esc(), &idle), Some(Action::Tree));
        state.editor.restore("draft".into());
        state
            .add_image(
                ImageData::from_bytes(&crate::raster::test_png()).unwrap(),
                None,
            )
            .unwrap();
        let text = state.editor.text.clone();
        state.menu.hint = NO_THINKING.into();
        assert_eq!(state.input(esc(), &active), Some(Action::Cancel));
        assert_eq!(state.editor.text, text);
        assert_eq!(state.images.len(), 1);
        assert_eq!(state.input(esc(), &idle), None);
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            let event = Event::Key(KeyEvent::new_with_kind(
                KeyCode::Esc,
                KeyModifiers::NONE,
                kind,
            ));
            assert_eq!(state.input(event, &active), None);
        }
        state.focus = Some("idle-child".into());
        assert_eq!(state.input(esc(), &active), None);
        state.compaction.phase = crate::protocol::CompactionPhase::Summarizing;
        assert_eq!(state.input(esc(), &idle), Some(Action::Cancel));
    }

    #[test]
    fn ctrl_c_clears_drafts_before_confirming_exit_on_empty_input() {
        let mut state = State::default();
        state.editor.restore("/draft\nsecond line".into());
        state
            .add_image(
                ImageData::from_bytes(&crate::raster::test_png()).unwrap(),
                None,
            )
            .unwrap();
        state.editor.limit_hit = true;
        let active = snapshot(vec![turn("id", "task", "partial", Status::Running)]);
        let press = ctrl('c');
        let hint = "Press Ctrl+C again to exit";
        assert_eq!(state.input(press.clone(), &active), Some(Action::Redraw));
        assert!(state.editor.text.is_empty() && state.images.is_empty());
        assert!(state.editor.thumbnails.is_empty() && !state.editor.limit_hit);
        assert!(!state.frame(&active, 1, "", 80, 24).text().contains(hint));
        assert_eq!(state.input(press.clone(), &active), Some(Action::Redraw));
        assert!(state.frame(&active, 1, "", 80, 24).text().contains(hint));
        for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
            let key = KeyEvent::new_with_kind(KeyCode::Char('c'), KeyModifiers::CONTROL, kind);
            assert_eq!(state.input(Event::Key(key), &active), None);
        }
        assert_eq!(state.input(press, &active), Some(Action::Detach));
    }

    #[test]
    fn ctrl_d_detaches_and_navigation_preserves_the_draft() {
        let mut state = State::default();
        state.editor.restore("draft".to_string());
        assert_eq!(state.handle_event(ctrl('d')), Some(Action::Detach));
        assert_eq!(state.editor.text, "draft");

        let release = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert_eq!(state.handle_event(release), None);
        assert_eq!(state.editor.text, "draft");

        state.editor.restore("abc".to_string());
        assert_eq!(state.handle_event(ctrl('a')), Some(Action::Redraw));
        assert_eq!(state.editor.cursor, 0);
        assert_eq!(state.handle_event(ctrl('e')), Some(Action::Redraw));
        assert_eq!(state.editor.cursor, 3);
        assert_eq!(
            state.handle_event(Event::Resize(30, 10)),
            Some(Action::Redraw)
        );
    }

    #[test]
    fn shortcuts_require_exact_modifiers_and_keep_legacy_controls() {
        let both = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let chord = |code| Event::Key(KeyEvent::new(code, both));
        let alias = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        let mut state = State::default();
        state.editor.restore("draft".into());
        for event in [
            chord(KeyCode::Char('o')),
            chord(KeyCode::Char('O')),
            alias('O'),
            Event::Key(KeyEvent::new(
                KeyCode::Char('o'),
                KeyModifiers::CONTROL | KeyModifiers::SUPER,
            )),
            Event::Key(KeyEvent::new(
                KeyCode::Char('o'),
                KeyModifiers::CONTROL | KeyModifiers::META,
            )),
            chord(KeyCode::Char('u')),
            alias('U'),
            chord(KeyCode::Char('d')),
            alias('D'),
            chord(KeyCode::Enter),
            alias('\r'),
            chord(KeyCode::Char('j')),
        ] {
            assert_eq!(state.handle_event(event), None);
            assert_eq!(state.editor.text, "draft");
        }
        assert!(!state.switcher.is_open());
        assert!(shifted_ctrl(KeyEvent::new(KeyCode::Char('c'), both), 'c'));
        assert!(shifted_ctrl(
            KeyEvent::new(KeyCode::Char('C'), KeyModifiers::CONTROL),
            'c'
        ));
        assert!(!shifted_ctrl(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            'c'
        ));
        assert!(!shifted_ctrl(
            KeyEvent::new(KeyCode::Char('C'), both | KeyModifiers::ALT),
            'c'
        ));
        assert!(state.handle_event(ctrl('o')).is_some());
        assert_eq!(state.handle_event(ctrl('d')), Some(Action::Detach));
        assert_eq!(state.handle_event(ctrl('u')), Some(Action::Redraw));
        assert!(state.editor.text.is_empty());
        state.editor.restore("draft".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit("draft".into()))
        );
        state.editor.restore("a".into());
        assert_eq!(
            state.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::SHIFT
            ))),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "a\n");
        assert_eq!(state.handle_event(ctrl('j')), Some(Action::Redraw));
        assert_eq!(state.editor.text, "a\n\n");
    }

    #[test]
    fn input_limit_counts_bytes_and_clears_after_backspace() {
        assert_eq!(MAX_PROMPT_BYTES, 256 * 1024);
        let mut editor = Editor::default();
        let long = "a".repeat(MAX_PROMPT_BYTES + 5);
        assert!(editor.insert_text(&long));
        assert_eq!(editor.text.len(), MAX_PROMPT_BYTES);
        assert!(editor.limit_hit);
        assert!(!editor.insert_char('b'));
        assert!(!editor.insert_text("b"));
        assert!(editor.backspace());
        assert!(!editor.limit_hit);
        assert!(editor.insert_char('b'));
        assert!(!editor.limit_hit);
        assert_eq!(editor.text.len(), MAX_PROMPT_BYTES);

        // Clipping still allows submitting the clipped draft and resets limit_hit.
        let mut clipped = State::default();
        assert!(clipped.editor.insert_text(&long));
        assert!(clipped.editor.limit_hit);
        let notice = clipped.frame(&snapshot(vec![]), 1, "", 100, 12).text();
        assert!(
            notice.contains("Input clipped at 256 KiB · Enter to send or Ctrl+U to clear"),
            "{notice}"
        );
        assert_eq!(
            clipped.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit("a".repeat(MAX_PROMPT_BYTES)))
        );
        assert!(!clipped.editor.limit_hit);
        assert!(clipped.editor.text.is_empty());

        if MAX_PROMPT_BYTES >= 3 {
            let mut cjk = Editor::default();
            let long_cjk = "你".repeat(MAX_PROMPT_BYTES / 3 + 2);
            assert!(cjk.insert_text(&long_cjk));
            assert!(cjk.limit_hit);
            assert_eq!(cjk.text.len(), (MAX_PROMPT_BYTES / 3) * 3);
            assert_eq!(cjk.text.chars().count(), MAX_PROMPT_BYTES / 3);
            assert_eq!(cjk.cursor, cjk.text.len());
        }
    }

    #[test]
    fn paste_event_and_scroll_events() {
        let mut state = State::default();
        assert_eq!(
            state.handle_event(Event::Paste("hi\x1b[31m".to_string())),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "hi[31m");
        assert_eq!(state.handle_event(Event::Paste(String::new())), None);
        assert_eq!(
            state.handle_event(Event::Resize(20, 5)),
            Some(Action::Redraw)
        );

        let snap = snapshot(vec![turn(
            "t1",
            "question",
            &"line\n".repeat(40),
            Status::Completed,
        )]);
        state.frame(&snap, 2, "", 40, 10);
        assert!(state.max_scroll > 0);

        let scroll_up = || {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
        };
        let scroll_down = || {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
        };
        assert_eq!(state.handle_event(scroll_up()), Some(Action::Redraw));
        assert_eq!(state.scroll_back, SCROLL_STEP.min(state.max_scroll));
        assert_eq!(state.handle_event(scroll_down()), Some(Action::Redraw));
        assert_eq!(state.scroll_back, 0);
        assert_eq!(state.handle_event(scroll_down()), None);

        for _ in 0..100 {
            state.handle_event(key(KeyCode::PageUp));
        }
        assert_eq!(state.scroll_back, state.max_scroll);
        assert_eq!(state.handle_event(key(KeyCode::PageUp)), None);

        let mut small = snapshot(vec![turn("t1", "q", "short", Status::Completed)]);
        small.seq = snap.seq + 1;
        // A 10-row terminal can still scroll past the version and separator.
        state.frame(&small, 2, "", 40, 10);
        assert_eq!(state.scroll_back, 2);
        state.frame(&small, 2, "", 40, 12);
        assert_eq!(state.scroll_back, 0);
    }

    #[test]
    fn up_down_moves_to_edge_then_browses_prompts_without_scrolling() {
        let snap = snapshot(vec![turn(
            "t1",
            "question",
            &"line\n".repeat(40),
            Status::Completed,
        )]);
        let mut state = State::default();
        state.editor.restore("abc\ndef".into());
        state.frame(&snap, 2, "", 40, 10);
        assert!(state.max_scroll > 0);

        assert_eq!(state.handle_event(key(KeyCode::Up)), Some(Action::Redraw));
        assert_eq!(state.editor.cursor, 3);
        assert_eq!(state.scroll_back, 0);
        assert_eq!(state.handle_event(key(KeyCode::Up)), Some(Action::Redraw));
        assert_eq!(state.editor.cursor, 0);
        state.input(key(KeyCode::Up), &snap);
        assert_eq!(state.editor.text, "question");
        assert_eq!(state.editor.cursor, 0);
        assert_eq!(state.input(key(KeyCode::Up), &snap), None);
        state.input(key(KeyCode::Down), &snap);
        assert!(state.switcher.is_open());
        assert_eq!(state.editor.text, "abc\ndef");
        assert_eq!(state.scroll_back, 0);
        state.input(key(KeyCode::Esc), &snap);
        state.editor.move_end();
        state.input(key(KeyCode::Down), &snap);
        assert_eq!(state.editor.cursor, 4);
        assert!(!state.switcher.is_open());
        state.input(key(KeyCode::Down), &snap);
        assert!(state.switcher.is_open());
    }

    #[test]
    fn escape_restores_draft_and_edits_become_the_new_draft() {
        let snap = snapshot(vec![turn("1", "old", "", Status::Completed)]);
        let mut state = State::default();
        state.editor.insert_text("draft");
        for code in [KeyCode::Up, KeyCode::Up, KeyCode::Esc] {
            state.input(key(code), &snap);
        }
        assert_eq!(state.editor.text, "draft");
        for code in [
            KeyCode::Up,
            KeyCode::Char('x'),
            KeyCode::Up,
            KeyCode::Up,
            KeyCode::Down,
        ] {
            state.input(key(code), &snap);
        }
        assert_eq!(state.editor.text, "xold");
        assert!(state.switcher.is_open());
    }

    #[test]
    fn prompt_history_tracks_ids_and_restores_attachments() {
        let mut snap = snapshot(vec![
            turn("1", "first", "", Status::Completed),
            turn("2", "second", "", Status::Completed),
        ]);
        let mut state = State::default();
        state
            .add_image(
                ImageData::from_bytes(&crate::raster::test_png()).unwrap(),
                None,
            )
            .unwrap();
        state.input(key(KeyCode::Up), &snap);
        assert_eq!(state.editor.cursor, 0);
        state.input(key(KeyCode::Up), &snap);
        assert_eq!(state.editor.text, "second");
        assert!(state.images.is_empty());
        snap.turns.push(turn("3", "third", "", Status::Running));
        for (code, text) in [
            (KeyCode::Up, "first"),
            (KeyCode::Down, "second"),
            (KeyCode::Down, "third"),
        ] {
            state.input(key(code), &snap);
            assert_eq!(state.editor.text, text);
        }
        state.input(key(KeyCode::Down), &snap);
        assert_eq!(state.images.len(), 1);
        assert_eq!(state.editor.text, image_label(0));
        assert!(state.switcher.is_open());
    }

    #[test]
    fn new_command_never_becomes_a_model_prompt() {
        for focus in [None, Some("checker".to_owned())] {
            let mut state = State {
                focus,
                ..State::default()
            };
            state.editor.restore("/n".into());
            assert_eq!(state.handle_event(key(KeyCode::Tab)), Some(Action::Redraw));
            assert_eq!(state.editor.text, "/new");
            assert_eq!(state.handle_event(key(KeyCode::Enter)), Some(Action::New));
            assert!(state.editor.text.is_empty());
            state.editor.restore("/new extra".into());
            assert_eq!(
                state.handle_event(key(KeyCode::Enter)),
                Some(Action::Redraw)
            );
            assert_eq!(state.editor.text, "/new extra");
        }
    }

    #[test]
    fn provider_command_lists_completes_and_starts_a_new_session() {
        let snap = snapshot(vec![]);
        let mut state = State::default();
        state.menu.providers = vec!["local".into(), "work".into()];
        state.provider = Some("work".into());

        state.editor.restore("/pro".into());
        assert_eq!(state.handle_event(key(KeyCode::Tab)), Some(Action::Redraw));
        assert_eq!(state.editor.text, "/provider ");
        let frame = state.frame(&snap, 1, "", 100, 24);
        assert_frame_safe(&frame, 100, 24);
        let text = frame.text();
        assert!(
            text.contains("local") && text.contains("work") && text.contains("current"),
            "{text}"
        );
        assert_eq!(state.handle_event(key(KeyCode::Tab)), Some(Action::Redraw));
        assert_eq!(state.editor.text, "/provider local");
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Provider("local".into()))
        );

        state.menu.reset();
        state.editor.restore("/provider".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "/provider ");
        assert_eq!(state.handle_event(key(KeyCode::Down)), Some(Action::Redraw));
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Provider("work".into()))
        );
        assert!(state.editor.text.is_empty());

        state.editor.restore("/provider missing".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "/provider missing");
        assert!(state.menu.hint.contains("Unknown provider"));

        state.editor.restore("/provider a b".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "/provider a b");
        assert!(state.menu.hint.contains("Use /provider NAME"));

        state.focus = Some("worker".into());
        state.editor.restore("/provider work".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert!(state.menu.hint.contains("Select main"));
        state.focus = None;

        state.menu.hint.clear();
        state.show_status = true;
        let status = state.frame(&snap, 1, "", 80, 24).text();
        assert!(status.contains("1 connected  ·  work"), "{status}");
        let mut empty = State::default();
        assert_eq!(empty.slash("/provider".into()), Action::Redraw);
        assert!(empty.menu.hint.contains("No providers"));
        for width in [1, 5, 10, 20, 40, 80] {
            for height in [1, 2, 3, 5, 10, 24] {
                let frame = state.frame(&snap, 1, "", width, height);
                assert_frame_safe(&frame, width, height);
            }
        }
    }

    #[test]
    fn compact_command_is_local_and_escape_cancels_compaction() {
        let mut state = State::default();
        state.editor.restore("/compact".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Compact)
        );
        assert!(state.editor.text.is_empty());
        state.editor.restore("/compact extra".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "/compact extra");

        // Escape cancels session compaction even in a focused agent view.
        state.focus = Some("checker".into());
        state.compaction = crate::protocol::CompactionState {
            started_at_ms: None,
            phase: crate::protocol::CompactionPhase::Summarizing,
            percent: 35,
            automatic: false,
            message: Some("1/4 parts".into()),
        };
        assert!(state.compaction.is_active());
        assert_eq!(state.handle_event(ctrl('c')), Some(Action::Redraw));
        assert!(state.editor.text.is_empty());
        assert_eq!(state.handle_event(key(KeyCode::Esc)), Some(Action::Cancel));
        let snap = snapshot(vec![turn("a", "question", "answer", Status::Completed)]);
        let frame = state.frame(&snap, 1, "", 100, 24);
        assert_frame_safe(&frame, 100, 24);
        assert!(frame.text().contains("Compacting · Summarizing 35%"));
        assert!(frame.text().contains("Esc to cancel"));

        // A focused agent's own stop action is unchanged once compaction ends.
        state.compaction = crate::protocol::CompactionState::idle();
        state.roster.push(crate::protocol::AgentInfo {
            name: "checker".into(),
            running: true,
            ..Default::default()
        });
        assert_eq!(
            state.handle_event(key(KeyCode::Esc)),
            Some(Action::Agents(crate::protocol::AgentOp::Stop(
                "checker".into()
            )))
        );
    }

    #[test]
    fn status_keeps_tool_mode_and_id_when_the_title_is_long() {
        use crate::protocol::{ToolMode, Workspace};
        let root = tempfile::tempdir().unwrap();
        let mut state = State {
            workspace: Some(
                Workspace::at(root.path().canonicalize().unwrap(), ToolMode::Full).unwrap(),
            ),
            show_status: true,
            ..State::default()
        };
        let mut snap = snapshot(vec![]);
        snap.id = "0123456789abcdef0123456789abcdef".into();
        snap.title = "a long session title ".repeat(5);
        let status = state.frame(&snap, 2, "", 80, 24).text();
        assert!(
            status.contains("2 connected  ·  full") && status.contains(&snap.id),
            "{status}"
        );
        state.focus = Some("reader".into());
        let mut child = snapshot(vec![]);
        child.id = "internal-agent-id".into();
        child.title.clear();
        state.child = Some(child);
        let status = state.frame(&snap, 2, "", 80, 24).text();
        assert!(!status.contains("internal-agent-id"));
        assert!(
            status.contains("2 connected  ·  full") && status.contains(&snap.id),
            "{status}"
        );
        state.roster.push(crate::protocol::AgentInfo {
            name: "reader".into(),
            profile: "inspector".into(),
            ..Default::default()
        });
        let status = state.frame(&snap, 2, "", 80, 24).text();
        assert!(
            status.contains("session full · inspector") && status.contains(&snap.id),
            "{status}"
        );
    }

    #[test]
    fn stats_command_shows_latest_finished_turn_with_statistics() {
        let mut state = State::default();
        assert_eq!(state.slash("/stats".into()), Action::Redraw);
        assert!(state.menu.hint.contains("No completed turn statistics"));
        let stats = crate::metrics::Stats {
            requests: 1,
            tool_calls: 2,
            elapsed_ms: 34,
            ..Default::default()
        };
        let expected = "requests 1 · tools 2 · elapsed 34ms".to_string();
        let mut older = turn("older", "question", "answer", Status::Completed);
        older.stats = Some(Box::new(stats));
        let snap = snapshot(vec![
            older,
            turn("latest", "question", "answer", Status::Completed),
        ]);
        let frame = state.frame(&snap, 1, "", 80, 24);
        assert_frame_safe(&frame, 80, 24);
        state.menu.hint.clear();
        assert_eq!(state.slash("/stats".into()), Action::Redraw);
        assert_eq!(state.menu.hint, expected);
        let frame = state.frame(&snap, 1, "", 80, 24);
        assert_frame_safe(&frame, 80, 24);
        let narrow = state.frame(&snap, 1, "", 40, 24).text();
        assert!(
            narrow.contains("requests 1")
                && narrow.contains("tools 2")
                && narrow.contains("elapsed 34ms"),
            "{narrow}"
        );
        for width in [1, 5, 10, 20, 40, 80] {
            for height in [1, 2, 3, 8, 24] {
                let frame = state.frame(&snap, 1, "", width, height);
                assert_frame_safe(&frame, width, height);
            }
        }

        let mut active = State::default();
        let running_snap = snapshot(vec![turn("run", "question", "", Status::Running)]);
        let frame = active.frame(&running_snap, 1, "", 80, 24);
        assert_frame_safe(&frame, 80, 24);
        assert_eq!(active.slash("/stats".into()), Action::Stats);
        assert_eq!(
            stats_summary(&crate::metrics::Stats {
                requests: 2,
                tool_calls: 3,
                elapsed_ms: 5,
                ..Default::default()
            }),
            "requests 2 · tools 3 · elapsed 5ms"
        );

        state.menu.hint.clear();
        state.editor.restore("/status".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        let frame = state.frame(&snap, 1, "", 80, 24);
        assert_frame_safe(&frame, 80, 24);
        assert!(frame.text().contains("1 connected"));
        state.editor.restore("/".into());
        let menu = state.frame(&snap, 1, "", 120, 30).text();
        assert!(
            menu.contains("/stats") && menu.contains("latest completed turn"),
            "{menu}"
        );
    }

    #[test]
    fn version_scrolls_away_and_status_is_local_and_temporary() {
        let snap = Snapshot {
            choice: None,
            id: "0123456789abcdef0123456789abcdef".into(),
            title: "Review the parser".into(),
            seq: 0,
            turns: vec![],
        };
        let mut state = State::default();
        let frame = state.frame(&snap, 2, "", 80, 24);
        assert_frame_safe(&frame, 80, 24);
        let text = frame.text();
        let version = concat!("v", env!("CARGO_PKG_VERSION"));
        assert_eq!(frame.lines[0].text.trim(), version);
        for hidden in [
            "X Harness",
            "▄",
            "Review the parser",
            "connected",
            "Connecting",
            "01234567",
        ] {
            assert!(!text.contains(hidden), "{hidden} was visible");
        }
        assert_eq!(state.frame(&snap, 3, "", 80, 24).lines, frame.lines);
        state.editor.restore("/status".to_owned());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert!(state.editor.text.is_empty());
        let status = state.frame(&snap, 2, "", 80, 24).text();
        assert!(status.contains("2 connected") && status.contains("Review the parser"));
        assert!(
            state
                .frame(&snap, 1, "", 80, 24)
                .text()
                .contains("1 connected")
        );
        assert_eq!(state.handle_event(key(KeyCode::Esc)), Some(Action::Redraw));
        assert_eq!(state.frame(&snap, 1, "", 80, 24).lines, frame.lines);
        state.editor.restore("/status".into());
        state.handle_event(key(KeyCode::Enter));
        state.handle_event(key(KeyCode::Char('a')));
        let draft = state.frame(&snap, 1, "", 80, 24).text();
        assert!(draft.contains("  a") && !draft.contains("connected"));
        let history = snapshot(
            (0..10)
                .map(|i| turn(&i.to_string(), "question", "answer", Status::Completed))
                .collect(),
        );
        assert!(
            !state
                .frame(&history, 1, "", 80, 12)
                .text()
                .contains(version)
        );
        state.scroll_up(usize::MAX);
        let top = state.frame(&history, 1, "", 80, 12);
        assert_eq!(top.lines[0].text.trim(), version);
        assert!(text.contains("No model configured"));
        assert!(!text.contains("Type a message"));
        assert!(
            frame.lines[frame.cursor.unwrap().1 as usize]
                .text
                .trim()
                .is_empty()
        );
        assert!(!text.contains(&snap.id));
        assert!(!text.contains("seq 0") && !text.contains("queued 0"));
        assert!(
            frame.cursor.unwrap().1 == 21,
            "anchor the composer above its rule and footer"
        );
    }

    #[test]
    fn composer_survives_short_windows_and_long_titles() {
        let mut state = State::default();
        let mut snap = snapshot(vec![turn("a", "prompt", "response", Status::Running)]);
        snap.title = "会话".repeat(40);
        state.editor.restore("多行输入\nsecond line".into());
        for height in 1..=18 {
            for width in [1, 3, 7, 8, 14, 20, 32, 47, 48, 60, 80, 120] {
                for notice in ["", "Unable to send"] {
                    let frame = state.frame(&snap, 12, notice, width, height);
                    assert_frame_safe(&frame, width, height);
                    assert!(frame.cursor.is_some());
                    if width >= 32 && height >= 6 {
                        assert!(!frame.text().contains("connected"));
                        assert!(frame.text().contains("second line"));
                        assert!(frame.text().contains(notice));
                    }
                }
            }
        }
    }

    #[test]
    fn activity_follows_the_current_turn_even_with_hidden_thinking() {
        use crate::detail::{Detail, Kind};
        use crate::protocol::{Anchor, Guidance, ToolStatus, ToolStep};
        let mut state = State::new(0, ThinkingDisplay::Hidden);
        let mut snap = snapshot(vec![turn("t", "question", "", Status::Running)]);
        let rule = |state: &mut State, snap: &Snapshot| {
            let frame = state.frame(snap, 1, "", 64, 18);
            frame.lines[frame.cursor.unwrap().1 as usize - 1]
                .text
                .clone()
        };
        assert!(rule(&mut state, &snap).starts_with("── • Working ─"));
        state.transcript.update(
            false,
            vec![Detail {
                turn: "t".into(),
                at: Anchor { offset: 0, seq: 1 },
                kind: Kind::Thinking,
                text: "not for display".into(),
                preview: None,
                started_ms: Some(1),
                elapsed_ms: None,
            }],
        );
        assert!(rule(&mut state, &snap).starts_with("── • Thinking ─"));
        assert!(
            !state
                .frame(&snap, 1, "", 64, 18)
                .text()
                .contains("not for display")
        );
        snap.turns[0].tools.push(ToolStep {
            index: 0,
            name: "shell".into(),
            status: ToolStatus::Running,
            at: Anchor { offset: 0, seq: 2 },
            agent: None,
        });
        assert!(rule(&mut state, &snap).starts_with("── • Running ─"));
        snap.turns[0].tools[0].status = ToolStatus::Done;
        assert!(rule(&mut state, &snap).starts_with("── • Running ─"));
        snap.turns[0].output = "answer".into();
        assert!(rule(&mut state, &snap).starts_with("── • Generating ─"));
        snap.turns[0].guidance.push(Guidance {
            id: "g".into(),
            prompt: "continue".into(),
            at: Anchor { offset: 6, seq: 5 },
        });
        assert!(rule(&mut state, &snap).starts_with("── • Working ─"));
        for status in [Status::Completed, Status::Cancelled, Status::Interrupted] {
            snap.turns[0].status = status;
            assert_eq!(rule(&mut state, &snap), "─".repeat(64));
        }
    }

    #[test]
    fn frame_shows_chat_running_queue_notice_and_cursor() {
        let snap = Snapshot {
            choice: None,
            id: "sess-42".to_string(),
            title: "demo".to_string(),
            seq: 9,
            turns: vec![
                turn("t1", "first prompt", "first output", Status::Completed),
                turn("t2", "second prompt", "working...", Status::Running),
                turn("t3", "third prompt", "", Status::Queued),
            ],
        };
        let mut state = State::default();
        state.editor.restore("abc".to_string());
        let frame = state.frame(&snap, 3, "notice here", 80, 26);
        assert_frame_safe(&frame, 80, 26);
        let joined = frame.text();
        assert!(!joined.contains("sess-42"));
        assert!(!joined.contains("connected"));
        assert!(joined.contains("No model configured"));
        assert!(!joined.contains("demo"));
        assert!(!joined.contains("3 turns"));
        assert!(joined.contains("── • Generating · 1 queued ─"));
        assert!(!joined.contains("cancelled 0"));
        assert!(joined.contains("  first prompt"));
        assert!(joined.contains("  first output"));
        assert!(joined.contains("  second prompt"));
        assert!(joined.contains("  working..."));
        assert!(joined.contains("  third prompt"));
        assert!(joined.contains("○ Queued"));
        assert!(!joined.contains("[completed]"));
        assert!(joined.contains("notice here"));
        assert!(joined.contains("  abc"));
        assert!(!joined.contains("Ctrl+T") && !joined.contains("Ctrl+O"));
        assert!(!joined.contains("/ commands") && !joined.contains("●"));
        let (col, row) = frame.cursor.unwrap();
        assert_eq!(col, 5);
        assert_eq!(frame.lines[row as usize].text, "  abc");
    }

    #[test]
    fn frame_distinguishes_pending_steering_from_queued() {
        let mut steering_turn = turn("t2", "steer prompt", "", Status::Queued);
        steering_turn.steering = true;
        let only_steering = Snapshot {
            choice: None,
            id: "sess-1".to_string(),
            title: "demo".to_string(),
            seq: 10,
            turns: vec![
                turn("t1", "first prompt", "working...", Status::Running),
                steering_turn.clone(),
            ],
        };
        let mut state = State::default();
        let frame = state.frame(&only_steering, 1, "", 80, 20);
        assert_frame_safe(&frame, 80, 20);
        let text = frame.text();
        assert!(text.contains("── • Generating · 1 steering ─"));
        assert!(!text.contains("queued"));
        assert!(text.contains("↳ Steering"));
        assert!(!text.contains("○ Queued"));

        let mut both = Snapshot {
            seq: 11,
            turns: vec![
                turn("t1", "first prompt", "working...", Status::Running),
                steering_turn,
                turn("t3", "queued prompt", "", Status::Queued),
            ],
            ..only_steering
        };
        let frame = state.frame(&both, 1, "", 80, 24);
        assert_frame_safe(&frame, 80, 24);
        let text = frame.text();
        assert!(text.contains("── • Generating · 1 steering · 1 queued ─"));
        assert!(text.contains("↳ Steering"));
        assert!(text.contains("○ Queued"));

        both.seq = 12;
        both.turns[0].status = Status::Completed;
        both.turns[1].steering = false;
        let frame = state.frame(&both, 1, "", 80, 24);
        assert_frame_safe(&frame, 80, 24);
        let text = frame.text();
        assert!(text.contains("── 2 queued ─"));
        assert!(!text.contains("steering"));
        assert!(!text.contains("↳ Steering"));
        assert!(text.contains("○ Queued"));
    }

    #[test]
    fn unconfigured_model_is_independent_of_title() {
        let unconfigured = Snapshot {
            choice: None,
            id: "no-model".to_string(),
            title: "历史会话".to_string(),
            seq: 0,
            turns: Vec::new(),
        };
        let mut state = State::default();
        let frame = state.frame(&unconfigured, 0, "", 80, 6);
        let joined = frame.text();
        assert!(joined.contains("No model configured"));
        assert!(!joined.contains("历史会话"));

        let live = Snapshot {
            choice: None,
            id: "abc".to_string(),
            title: "real".to_string(),
            seq: 0,
            turns: Vec::new(),
        };
        let frame = state.frame(&live, 0, "", 80, 6);
        assert!(frame.text().contains("No model configured"));
    }

    #[test]
    fn ansi_control_characters_never_reach_frame_lines() {
        let evil = "\x1b[2J\x1b[31mRED\x07\r\nline2\tend";
        let snap = Snapshot {
            choice: None,
            id: "id\x1b[31m".to_string(),
            title: "title\x1b[2J".to_string(),
            seq: 1,
            turns: vec![turn(
                "t",
                &format!("prompt {evil}"),
                &format!("output {evil}"),
                Status::Completed,
            )],
        };
        let mut state = State::default();
        state.editor.restore("draft\x1b[2J".to_string());
        let frame = state.frame(&snap, 1, &format!("notice {evil}"), 40, 12);
        assert_frame_safe(&frame, 40, 12);
        let joined = frame.text();
        assert!(joined.contains("RED"));
        assert!(!joined.contains('\x1b'));
        assert!(!joined.contains('\x07'));
        assert!(!joined.contains('\r'));
    }

    #[test]
    fn short_chats_end_one_row_above_the_composer_and_keep_the_version_first() {
        let mut state = State::default();
        let snap = snapshot(vec![turn("a", "hi", "hello", Status::Completed)]);
        for height in [12, 25, 42] {
            let frame = state.frame(&snap, 1, "", 80, height);
            let input = frame.cursor.unwrap().1 as usize;
            assert_eq!(
                frame.lines[0].text.trim(),
                concat!("v", env!("CARGO_PKG_VERSION"))
            );
            assert_eq!(frame.lines[input - 3].text.trim(), "hello");
            assert_eq!(frame.lines[input - 6].text.trim(), "hi");
            assert!(frame.lines[input - 2].text.is_empty());
            for index in [input - 7, input - 6, input - 5] {
                let mut bytes = Vec::new();
                frame.lines[index].write(
                    &mut bytes,
                    &Palette::choose(
                        &Default::default(),
                        "xterm-256color",
                        "truecolor",
                        "",
                        false,
                    ),
                );
                assert!(
                    String::from_utf8(bytes)
                        .unwrap()
                        .contains("[48;2;71;83;99m")
                );
            }
        }
    }

    #[test]
    fn prompt_and_reply_keep_text_without_decorations_or_color() {
        let snap = snapshot(vec![
            turn("a", "中文\n多行", "partial", Status::Interrupted),
            turn("b", "next", "", Status::Queued),
        ]);
        let mut bytes = Vec::new();
        let mut transcript = transcript::Transcript::default();
        let count = transcript.layout(&snap, 32);
        let lines = transcript.visible(0, count);
        for start in 0..=count {
            for size in 0..=count {
                assert_eq!(
                    transcript.visible(start, size),
                    lines[start..(start + size).min(count)]
                );
            }
        }
        for row in &lines {
            row.write(&mut bytes, &Palette::default());
            bytes.push(b'\n');
            assert!(row.width() <= 32);
        }
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains('\x1b'));
        assert!(text.contains("中文") && text.contains("多行"));
        assert!(text.contains("partial\n ! Interrupted"));
        assert!(text.contains("next") && text.contains("○ Queued"));
    }

    #[test]
    fn full_response_scrolls_past_the_version_and_back_to_the_first_row() {
        let output = (0..80)
            .map(|i| format!("row-{i:02} {}\n", "word ".repeat(12)))
            .collect::<String>();
        let snap = snapshot(vec![turn("t", "question", &output, Status::Completed)]);
        let mut state = State::default();
        let mut frame = state.frame(&snap, 2, "", 80, 14);
        assert!(frame.text().contains("row-79"));
        assert!(!frame.text().contains(env!("CARGO_PKG_VERSION")));
        let mut pages = String::new();
        loop {
            assert_frame_safe(&frame, 80, 14);
            pages.push_str(&frame.text());
            if state.handle_event(key(KeyCode::PageUp)).is_none() {
                break;
            }
            frame = state.frame(&snap, 2, "", 80, 14);
        }
        assert!(frame.lines[0].text.contains(env!("CARGO_PKG_VERSION")));
        for i in 0..80 {
            assert!(pages.contains(&format!("row-{i:02}")), "missing row {i}");
        }
        assert!(frame.text().contains("  question"));
        state.scroll_down(usize::MAX);
        assert!(state.frame(&snap, 2, "", 80, 14).text().contains("row-79"));
    }

    #[test]
    fn menu_and_fold_widths_preserve_the_local_draft() {
        let snap = snapshot(vec![turn(
            "s",
            "中文",
            "# 结果\n```rust\nlet x = 1;\n```",
            Status::Completed,
        )]);
        let mut state = State {
            model: Some("group/deepseek-flash".into()),
            effort: Some("persistent".into()),
            ..State::default()
        };
        state.menu.skills.push(("sample".into(), "中文指令".into()));
        state.editor.restore("/skill s".into());
        for width in 1..=100 {
            for height in [1, 2, 3, 5, 7, 12, 24] {
                let frame = state.frame(&snap, 1, "", width, height);
                assert_frame_safe(&frame, width, height);
            }
        }
        assert_eq!(state.handle_event(key(KeyCode::Tab)), Some(Action::Redraw));
        assert_eq!(state.editor.text, "/skill sample ");
        state.handle_event(ctrl('t'));
        state.handle_event(ctrl('o'));
        assert_eq!(state.editor.text, "/skill sample ");
        assert!(state.transcript.thinking && state.transcript.expanded);
    }

    #[test]
    fn narrow_unicode_sizes_never_overflow_or_panic() {
        let snap = Snapshot {
            choice: None,
            id: "s".to_string(),
            title: "标题".to_string(),
            seq: 1,
            turns: vec![turn(
                "t",
                "你好世界",
                "输出很长的内容\n第二行",
                Status::Running,
            )],
        };
        for width in 1..=14usize {
            for height in 1..=8usize {
                let mut state = State::default();
                state.editor.restore("草稿abc".to_string());
                let frame = state.frame(&snap, 1, "提示", width, height);
                assert_frame_safe(&frame, width, height);
                assert!(frame.cursor.is_some());
            }
        }
    }

    #[test]
    fn typing_and_presence_changes_reuse_layout_until_a_revision_or_resize() {
        let mut state = State::default();
        let mut snap = snapshot(vec![turn(
            "a",
            "first message",
            "first output",
            Status::Running,
        )]);
        let wide = state.frame(&snap, 1, "", 80, 20);
        let cached = state.transcript.first_buffer();
        state.editor.restore("local draft".to_string());
        let typed = state.frame(&snap, 2, "", 80, 20);
        assert_eq!(cached, state.transcript.first_buffer());
        assert!(typed.text().contains("local draft") && !typed.text().contains("connected"));
        assert!(wide.text().contains("first output"));
        snap.turns[0].output.push_str(" continues");
        snap.seq += 1;
        let delta = state.frame(&snap, 2, "", 80, 20);
        assert!(delta.text().contains("first output continues"));
        let narrow = state.frame(&snap, 2, "", 16, 20);
        assert_frame_safe(&narrow, 16, 20);
        assert!(narrow.text().contains("continues"));
        let restored = state.frame(&snap, 2, "", 80, 20);
        assert_eq!(delta.lines, restored.lines);
        snap.id = "different".to_owned();
        snap.turns.clear();
        assert!(
            !state
                .frame(&snap, 2, "", 80, 20)
                .text()
                .contains("first output")
        );
    }

    #[test]
    fn scrolling_reveals_older_lines_and_clamps() {
        let turns = (0..5)
            .map(|i| {
                turn(
                    &format!("t{i}"),
                    &format!("prompt {i}"),
                    &format!("output {i}"),
                    Status::Completed,
                )
            })
            .collect();
        let snap = snapshot(turns);
        let mut state = State::default();
        let bottom = state.frame(&snap, 0, "", 50, 10);
        let bottom_text = bottom.text();
        assert!(bottom_text.contains("prompt 4"));
        assert!(!bottom_text.contains("prompt 0"));
        assert_eq!(state.max_scroll, 26);

        state.scroll_back = state.max_scroll;
        let top = state.frame(&snap, 0, "", 50, 10);
        let top_text = top.text();
        assert!(top_text.contains("prompt 0"));
        assert!(top_text.contains(chat::JUMP_HINT));
        assert!(!top_text.contains('↑'));

        let mut newer = snap.clone();
        newer.seq += 1;
        newer
            .turns
            .push(turn("5", "new task", "new reply", Status::Completed));
        let unchanged = state.frame(&newer, 2, "", 50, 10);
        assert_eq!(top.lines[1..6], unchanged.lines[1..6]);
        let mut other = State::default();
        let bottom = other.frame(&newer, 2, "", 50, 10);
        assert!(bottom.text().contains("new reply"));
    }

    #[test]
    fn jump_hit_tracks_the_visible_label_and_keeps_menu_and_caret() {
        let snap = snapshot(vec![turn(
            "id",
            "q",
            &"long answer\n".repeat(50),
            Status::Completed,
        )]);
        for width in [1, 5, 10, 20, 36, 80] {
            for height in [2, 3, 5, 8, 12, 25] {
                let mut state = State::default();
                state.editor.restore("/st".into());
                state.frame(&snap, 1, "", width, height);
                state.scroll_up(usize::MAX);
                let frame = state.frame(&snap, 1, "", width, height);
                assert_frame_safe(&frame, width, height);
                if let Some((row, span)) = &state.jump_hit {
                    assert!(*row < height && !span.is_empty() && span.end <= width);
                    assert!(frame.lines[*row].text.contains('↓'));
                }
                if width == 80 && height >= 12 {
                    assert!(frame.text().contains(chat::JUMP_HINT));
                    let (row, span) = state.jump_hit.clone().unwrap();
                    let outside = Event::Mouse(MouseEvent {
                        kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                        column: span.end as u16,
                        row: row as u16,
                        modifiers: KeyModifiers::NONE,
                    });
                    assert_eq!(state.handle_event(outside), None);
                    assert_eq!(
                        state.handle_event(Event::Key(KeyEvent::new(
                            KeyCode::End,
                            KeyModifiers::CONTROL
                        ))),
                        Some(Action::Redraw)
                    );
                    let bottom = state.frame(&snap, 1, "", width, height);
                    assert!(!bottom.text().contains(chat::JUMP_HINT));
                    assert!(bottom.text().contains("/status"));
                    assert_eq!(state.editor.cursor, 3);
                    assert_eq!(state.editor.text, "/st");
                }
            }
        }
    }

    #[test]
    fn composer_wraps_and_keeps_cursor_visible() {
        let snap = snapshot(Vec::new());
        let mut state = State::default();
        state.editor.restore("a".repeat(200));
        let frame = state.frame(&snap, 0, "", 20, 20);
        assert_frame_safe(&frame, 20, 20);
        let (col, row) = frame.cursor.unwrap();
        assert_eq!(col, 10);
        assert!(frame.lines[row as usize].text.ends_with(&"a".repeat(8)));
        assert!(!frame.text().contains('›'));

        state.editor.restore("ab\ncd".to_string());
        let frame = state.frame(&snap, 0, "", 20, 10);
        assert_frame_safe(&frame, 20, 10);
        let (col, row) = frame.cursor.unwrap();
        assert_eq!(col, 4);
        assert_eq!(frame.lines[row as usize].text, "  cd");
    }

    #[test]
    fn word_wrap_and_deletion_keep_user_perceived_characters_intact() {
        let combined = "e\u{301}";
        let joined = "\u{1f469}\u{200d}\u{1f4bb}";
        let mut editor = Editor::default();
        editor.restore(format!("{combined}{joined}x"));
        assert!(editor.move_left());
        assert!(editor.backspace());
        assert_eq!(editor.text, format!("{combined}x"));
        assert!(editor.move_home());
        assert!(editor.delete());
        assert_eq!(editor.text, "x");
        assert_eq!(wrap_plain(joined, 2), [joined]);
        assert_eq!(wrap_plain("你好", 1), ["?", "?"]);
        assert_eq!(truncate_line(joined, 2), joined);
        assert_eq!(wrap_plain("one two three", 9), ["one two", "three"]);
        assert_eq!(wrap_plain("hello world", 5), ["hello", "world"]);
        assert_eq!(wrap_plain("  abcd", 5), ["  abc", "d"]);
        assert_eq!(wrap_plain("a\n\nb", 4), ["a", "", "b"]);
        let draft = layout_draft("one two three", 8, 9);
        assert_eq!((draft.cursor_line, draft.cursor_col), (1, 0));
        assert_eq!(draft.lines.concat(), "one two three");
        let draft = layout_draft(joined, joined.len(), 2);
        assert_eq!((draft.cursor_line, draft.cursor_col), (1, 0));
        let mut limited = Editor::default();
        limited.insert_text(&format!("{}{combined}", "x".repeat(MAX_PROMPT_BYTES - 1)));
        assert_eq!(limited.text.len(), MAX_PROMPT_BYTES - 1);
        assert!(limited.limit_hit);
    }

    #[test]
    fn draft_layout_maps_wrap_boundary_cursor() {
        let layout = layout_draft("abcd", 2, 2);
        assert_eq!(layout.lines, vec!["ab".to_string(), "cd".to_string()]);
        assert_eq!(layout.cursor_line, 1);
        assert_eq!(layout.cursor_col, 0);

        let layout = layout_draft("ab\ncd", 3, 10);
        assert_eq!(layout.lines, vec!["ab".to_string(), "cd".to_string()]);
        assert_eq!(layout.cursor_line, 1);
        assert_eq!(layout.cursor_col, 0);
    }

    #[test]
    fn agents_menu_shows_main_snapshot_model_and_keeps_the_local_draft() {
        let now = agents::now_ms();
        let reviewer = crate::protocol::AgentInfo {
            name: "reviewer".into(),
            profile: "review".into(),
            running: true,
            queued: 0,
            task: Some("Review parser".into()),
            started_at_ms: Some(now.saturating_sub(39_000)),
            progress: Some(crate::protocol::AgentProgress::default()),
            ..Default::default()
        };
        let mut state = State {
            model: Some("group/example-2".into()),
            effort: Some("low".into()),
            ..State::default()
        };
        state.roster = vec![reviewer];
        let snap = snapshot(vec![
            turn("done", "older question", "answer", Status::Completed),
            turn("run", "current main task", "", Status::Running),
        ]);
        state.editor.restore("draft".into());
        assert_eq!(state.handle_event(ctrl('x')), Some(Action::Redraw));
        assert!(state.switcher.is_open());
        let frame = state.frame(&snap, 1, "", 120, 32);
        assert_frame_safe(&frame, 120, 32);
        let start = frame
            .lines
            .iter()
            .position(|line| line.text.contains("Agents 2"))
            .unwrap();
        let menu = &frame.lines[start..start + 5];
        assert_eq!(menu[0].text.trim(), "Agents 2");
        assert!(menu[1].text.is_empty());
        for expected in ["main", "current main task", "example-2 low"] {
            assert!(menu[2].text.contains(expected), "{:?}", menu[2].text);
        }
        for expected in ["reviewer", "Review parser", "working", "unknown", "review"] {
            assert!(menu[3].text.contains(expected), "{:?}", menu[3].text);
        }
        assert!(
            menu[4]
                .text
                .contains("↑↓ preview   Enter switch   Esc back")
        );
        assert!(!menu[2].text.contains("older question"));

        assert_eq!(state.handle_event(key(KeyCode::Down)), Some(Action::Redraw));
        assert_eq!(state.focus.as_deref(), Some("reviewer"));
        let frame = state.frame(&snap, 1, "", 120, 32);
        assert_frame_safe(&frame, 120, 32);
        assert_eq!(state.handle_event(key(KeyCode::Esc)), Some(Action::Redraw));
        assert_eq!(state.focus, None);
        assert_eq!(state.editor.text, "draft");
        assert!(!state.switcher.is_open());

        let mut idle = snapshot(vec![turn(
            "latest",
            "latest main prompt",
            "done",
            Status::Completed,
        )]);
        idle.seq += 1;
        state.editor.restore("draft".into());
        state.handle_event(ctrl('x'));
        let frame = state.frame(&idle, 1, "", 120, 32);
        let start = frame
            .lines
            .iter()
            .position(|line| line.text.contains("Agents 2"))
            .unwrap();
        let menu = &frame.lines[start..start + 5];
        assert!(menu[2].text.contains("main"));
        assert!(
            menu[2].text.contains("latest main prompt"),
            "{:?}",
            menu[2].text
        );
        assert!(!menu[2].text.contains("older question"));
        state.handle_event(key(KeyCode::Esc));
        assert_eq!(state.editor.text, "draft");
    }

    #[test]
    fn approval_commands_show_request_details_and_route_through_agents_action() {
        use crate::protocol::{AgentApproval, AgentInfo, AgentOp};
        let agent = |name: &str, approval: Option<AgentApproval>| AgentInfo {
            name: name.into(),
            running: true,
            approval,
            ..Default::default()
        };
        let approval = AgentApproval {
            id: "req-123".into(),
            tool: "shell".into(),
            summary: "Run cargo test".into(),
            user_only: true,
        };
        let mut state = State::default();
        state.agents(
            vec![
                agent("reviewer", Some(approval.clone())),
                agent("helper", None),
            ],
            false,
        );
        let hint = state.approval_hint.clone();
        assert!(
            hint.contains("req-123")
                && hint.contains("shell")
                && hint.contains("Run cargo test")
                && hint.contains("arguments")
        );
        assert!(state.menu.approvals.iter().any(|(name, desc)| {
            name == "reviewer" && desc.contains("shell") && desc.contains("req-123")
        }));
        let snap = snapshot(vec![]);
        let frame = state.frame(&snap, 1, "", 160, 24);
        assert_frame_safe(&frame, 160, 24);
        assert!(frame.text().contains("req-123"));

        state.editor.restore("/approve reviewer".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert!(
            state.menu.hint.contains("req-123")
                && state.menu.hint.contains("shell")
                && state.menu.hint.contains("Run cargo test")
                && state.menu.hint.contains("arguments")
        );
        assert_eq!(state.editor.text, "/approve reviewer ");

        state.editor.restore("/approve reviewer wrong".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert!(state.menu.hint.contains("does not match"));
        assert_eq!(state.editor.text, "/approve reviewer wrong");

        for (command, op) in [
            (
                "/approve reviewer req-123",
                AgentOp::Approve {
                    name: "reviewer".into(),
                    id: "req-123".into(),
                },
            ),
            (
                "/deny reviewer req-123",
                AgentOp::Deny {
                    name: "reviewer".into(),
                    id: "req-123".into(),
                },
            ),
        ] {
            state.editor.restore(command.into());
            assert_eq!(
                state.handle_event(key(KeyCode::Enter)),
                Some(Action::Agents(op))
            );
        }

        state.editor.restore("/approve helper req-123".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert!(state.menu.hint.contains("no pending approval"));
        assert_eq!(state.editor.text, "/approve helper req-123");

        state.editor.restore("/approve ".into());
        assert_eq!(state.handle_event(key(KeyCode::Tab)), Some(Action::Redraw));
        assert_eq!(state.editor.text, "/approve reviewer req-123");
        let mut next = approval;
        next.id = "req-456".into();
        state.agents(vec![agent("reviewer", Some(next))], false);
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert!(state.menu.hint.contains("does not match"));

        state.agents(vec![agent("reviewer", None)], false);
        assert!(state.approval_hint.is_empty());
    }

    #[test]
    fn focused_agent_footer_and_context_use_actual_model_and_effort() {
        use crate::protocol::{AgentInfo, Model};
        let now = agents::now_ms();
        let mut reviewer = AgentInfo {
            name: "reviewer".into(),
            running: true,
            model: Some("group/example-2".into()),
            effort: Some("high".into()),
            context_window: Some(200_000),
            started_at_ms: Some(now.saturating_sub(5_000)),
            ..Default::default()
        };
        reviewer.progress = Some(crate::protocol::AgentProgress::default());
        let mut state = State {
            model: Some("group/deepseek-flash".into()),
            effort: Some("persistent".into()),
            focus: Some("reviewer".into()),
            ..State::default()
        };
        state.menu.models = vec![
            Model {
                id: "group/deepseek-flash".into(),
                efforts: vec!["persistent".into()],
                context_window: Some(100_000),
            },
            Model {
                id: "group/example-2".into(),
                efforts: vec!["high".into()],
                context_window: Some(999_999),
            },
        ];
        state.roster = vec![reviewer.clone()];
        let mut child = snapshot(vec![turn("t", "review", "done", Status::Completed)]);
        child.turns[0].context_tokens = Some(50_000);
        state.child = Some(child);
        let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
        assert_frame_safe(&frame, 120, 24);
        let text = frame.text();
        assert!(text.contains("@reviewer · group/example-2"), "{text}");
        assert!(text.contains("50,000 / 200,000 (25%)"), "{text}");
        assert!(!text.contains("999,999"), "{text}");
        assert!(text.contains("high"), "{text}");

        state.provider = Some("work".into());
        reviewer.provider = Some("other".into());
        state.roster = vec![reviewer.clone()];
        let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
        let text = frame.text();
        assert!(text.contains("@reviewer · other/group/example-2"), "{text}");

        reviewer.model = None;
        reviewer.effort = None;
        reviewer.context_window = None;
        reviewer.provider = None;
        state.provider = None;
        state.roster = vec![reviewer];
        let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
        let text = frame.text();
        assert!(text.contains("@reviewer · unknown"), "{text}");
        assert!(!text.contains("persistent"), "{text}");
    }

    #[test]
    fn attachments_show_numbered_labels_and_submit_with_text() {
        let png = &crate::raster::test_png();
        let mut state = State::new(0, ThinkingDisplay::default());
        let snap = snapshot(vec![]);
        state
            .add_image(ImageData::from_bytes(png).unwrap(), None)
            .unwrap();
        state
            .add_image(ImageData::from_bytes(png).unwrap(), None)
            .unwrap();
        state.editor.insert_text("look");
        let frame = state.frame(&snap, 0, "", 40, 16);
        let text = frame
            .lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("[Image #1][Image #2]"), "{text}");
        assert!(text.contains("look"), "{text}");
        match state.submit().unwrap() {
            Action::SubmitWithImages { prompt, images } => {
                assert_eq!(prompt, "[Image #1][Image #2]look");
                assert_eq!(images.len(), 2);
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert!(state.images.is_empty());
        assert!(state.editor.text.is_empty());
    }

    #[test]
    fn enter_and_alt_enter_with_attached_images_produce_submit_and_enqueue() {
        let png = &crate::raster::test_png();
        let snap = snapshot(vec![turn("t", "question", "", Status::Running)]);
        let mut state = State::new(0, ThinkingDisplay::default());
        state
            .add_image(ImageData::from_bytes(png).unwrap(), None)
            .unwrap();
        state.editor.insert_text("look");
        match state.input(key(KeyCode::Enter), &snap).unwrap() {
            Action::SubmitWithImages { prompt, images } => {
                assert_eq!(prompt, "[Image #1]look");
                assert_eq!(images.len(), 1);
            }
            other => panic!("unexpected Enter action: {other:?}"),
        }
        assert!(state.images.is_empty());
        assert!(state.editor.text.is_empty());

        state
            .add_image(ImageData::from_bytes(png).unwrap(), None)
            .unwrap();
        state.editor.insert_text("later");
        let alt_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        match state.input(alt_enter, &snap).unwrap() {
            Action::EnqueueWithImages { prompt, images } => {
                assert_eq!(prompt, "[Image #1]later");
                assert_eq!(images.len(), 1);
            }
            other => panic!("unexpected Alt+Enter action: {other:?}"),
        }
        assert!(state.images.is_empty());
        assert!(state.editor.text.is_empty());
    }

    #[tokio::test]
    async fn attachments_clear_data_url_limits_and_agent_view() {
        let png = &crate::raster::test_png();
        let mut state = State::new(0, ThinkingDisplay::default());
        let url = ImageData::from_bytes(png).unwrap().data_url();
        let Some(Action::PasteImage(source)) = state.handle_event(Event::Paste(url.clone())) else {
            panic!("missing paste action")
        };
        let (image, thumb) = source.prepare().await.unwrap();
        state.add_image(image, thumb).unwrap();
        assert_eq!(state.images.len(), 1);
        assert_eq!(state.editor.text, "[Image #1]");
        assert_eq!(
            state.handle_event(Event::Paste("/tmp/icon.png".into())),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "[Image #1]/tmp/icon.png");
        assert_eq!(state.images.len(), 1);
        state.editor.restore("[Image #1]".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Backspace)),
            Some(Action::Redraw)
        );
        assert!(state.images.is_empty());
        state
            .add_image(ImageData::from_bytes(png).unwrap(), None)
            .unwrap();
        state.editor.restore("draft".into());
        assert_eq!(state.handle_event(ctrl('u')), Some(Action::Redraw));
        assert!(state.editor.text.is_empty() && state.images.is_empty());

        let image = ImageData::from_bytes(png).unwrap();
        for _ in 0..MAX_IMAGES {
            state.add_image(image.clone(), None).unwrap();
        }
        assert!(state.add_image(image, None).is_err());
        assert_eq!(state.images.len(), MAX_IMAGES);

        state.images.clear();
        state.editor.clear();
        state.focus = Some("worker".into());
        assert_eq!(state.handle_event(Event::Paste(url)), Some(Action::Redraw));
        assert!(state.images.is_empty());
        assert!(state.menu.hint.contains("not supported"));
        assert!(state.editor.text.is_empty());
    }

    #[tokio::test]
    async fn image_command_loads_relative_path_and_restores_failures() {
        let png = &crate::raster::test_png();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("pic.png"), png).unwrap();
        let mut state = State::new(0, ThinkingDisplay::default());
        state.directory = Some(tmp.path().to_path_buf());
        let Action::PasteImage(source) = state.slash("/image pic.png".into()) else {
            panic!("missing file action")
        };
        let (image, thumb) = source.prepare().await.unwrap();
        state.editor.clear();
        state.add_image(image, thumb).unwrap();
        assert_eq!(state.images.len(), 1);
        let Action::PasteImage(source) = state.slash("/image missing.png".into()) else {
            panic!("missing file action")
        };
        assert!(
            source
                .prepare()
                .await
                .unwrap_err()
                .to_string()
                .contains("cannot open image path")
        );
        assert_eq!(state.editor.text, "/image missing.png");
        state.editor.restore("[Image #1]".into());
        match state.submit().unwrap() {
            Action::SubmitWithImages { prompt, images } => {
                assert_eq!(prompt, "[Image #1]");
                assert_eq!(images.len(), 1);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn tree_panel_routes_input_cursor_and_mouse_inside_the_chat_frame() {
        let nodes = [
            crate::protocol::Node {
                id: "first".into(),
                parent: None,
                label: "question".into(),
                kind: "user".into(),
            },
            crate::protocol::Node {
                id: "second".into(),
                parent: Some("first".into()),
                label: "read".into(),
                kind: "tool".into(),
            },
        ];
        let open = |state: &mut State| {
            state.tree = Some(tree::Tree::new(7, nodes.to_vec(), Some("second")));
        };
        let main = snapshot(vec![turn("t", "question", "reply", Status::Completed)]);
        let mut state = State::new(0, ThinkingDisplay::default());
        open(&mut state);
        let frame = state.frame(&main, 0, "", 40, 16);
        assert!(frame.cursor.is_none());
        assert!(frame.text().contains("Session tree 2"));
        assert!(frame.text().contains("reply"));
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Navigate(7, "second".into()))
        );
        assert!(state.tree.is_none());
        open(&mut state);
        let frame = state.frame(&main, 0, "", 40, 16);
        let top = frame
            .lines
            .iter()
            .position(|line| line.text.starts_with("Session tree"))
            .unwrap();
        let click = Event::Mouse(MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 1,
            row: (top + 2) as u16,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            state.handle_event(click),
            Some(Action::Navigate(7, "first".into()))
        );
        assert!(state.tree.is_none());
        open(&mut state);
        assert_eq!(state.handle_event(ctrl('d')), Some(Action::Detach));
        assert!(state.tree.is_none());
        open(&mut state);
        assert_eq!(state.handle_event(ctrl('c')), Some(Action::Redraw));
        assert!(state.tree.is_none());
    }

    #[test]
    fn draft_commands_parse_and_dispatch_without_submitting() {
        assert_eq!(
            parse_draft_command("/draft save line one\nline two").unwrap(),
            DraftCommand::Save("line one\nline two".into())
        );
        assert_eq!(
            parse_draft_command("/draft save\n  indented").unwrap(),
            DraftCommand::Save("  indented".into())
        );
        assert_eq!(
            parse_draft_command("/draft list").unwrap(),
            DraftCommand::List
        );
        assert_eq!(
            parse_draft_command("/draft load").unwrap(),
            DraftCommand::Load(None)
        );
        assert_eq!(
            parse_draft_command("/draft load 2").unwrap(),
            DraftCommand::Load(Some(2))
        );
        assert_eq!(
            parse_draft_command("/draft load 2 ").unwrap(),
            DraftCommand::Load(Some(2))
        );
        assert!(parse_draft_command("/draft save").is_err());
        assert!(parse_draft_command("/draft load 0").is_err());
        assert!(parse_draft_command("/draft list extra").is_err());
        assert!(parse_draft_command("/draft unknown").is_err());

        let mut state = State::default();
        state.editor.restore("/draft save keep this".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert_eq!(
            state.pending_draft,
            Some(DraftCommand::Save("keep this".into()))
        );
        assert!(state.editor.text.is_empty());

        state.pending_draft = None;
        state.editor.restore("/draft list".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert_eq!(state.pending_draft, Some(DraftCommand::List));

        state.pending_draft = None;
        state.editor.restore("/draft save".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert!(state.pending_draft.is_none());
        assert_eq!(state.editor.text, "/draft save");
        assert!(state.menu.hint.contains("Usage: /draft save TEXT"));
    }

    #[test]
    fn draft_commands_reject_images_and_preserve_input() {
        let mut state = State::default();
        state.editor.restore("/draft save text only".into());
        state.images.push(crate::protocol::ImageData {
            mime: "image/png".into(),
            data: "AA==".into(),
        });
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "/draft save text only");
        assert_eq!(state.images.len(), 1);
        assert!(state.menu.hint.contains("text-only"));
    }

    #[test]
    fn web_draft_list_and_load_are_safe_and_text_only() {
        let drafts = parse_web_drafts(serde_json::json!({
            "drafts": [
                {"device": "web", "name": "Laptop", "text": "first\nline", "revision": 3},
                {"device": "phone", "name": "Phone", "text": "second", "revision": 7}
            ]
        }))
        .unwrap();
        let message = web_drafts_message(&drafts);
        assert!(message.contains("[1] web/Laptop r3: first line"));
        assert!(message.contains("[2] phone/Phone r7: second"));
        assert!(!message.contains('\n'));

        let mut state = State::default();
        let loaded = load_web_draft(&mut state, &drafts[0], 1).unwrap();
        assert_eq!(loaded, "Loaded draft 1 from web/Laptop");
        assert_eq!(state.editor.text, "first\nline");

        let keep = state.editor.text.clone();
        assert!(load_web_draft(&mut state, &drafts[1], 2).is_err());
        assert_eq!(state.editor.text, keep);

        let mut state = State::default();
        let too_large = WebDraft {
            device: "web".into(),
            name: "Laptop".into(),
            text: "x".repeat(MAX_PROMPT_BYTES + 1),
            revision: 1,
        };
        let error = load_web_draft(&mut state, &too_large, 1).unwrap_err();
        assert!(error.contains("too large"));
        assert!(state.editor.text.is_empty());
        assert!(parse_web_drafts(serde_json::json!({"drafts": "bad"})).is_err());
        assert_eq!(web_drafts_message(&[]), "No saved drafts");
    }

    #[test]
    fn truncation_handles_wide_characters_and_controls() {
        assert_eq!(truncate_line("abc", 3), "abc");
        assert_eq!(truncate_line("abcd", 3), "ab…");
        assert_eq!(truncate_line("你好世界", 5), "你好…");
        assert_eq!(truncate_line("\x1b[31mred", 10), "[31mred");
        assert_eq!(truncate_line("abc", 0), "");
    }

    fn detail(turn: &str, kind: crate::detail::Kind, text: &str) -> crate::detail::Detail {
        crate::detail::Detail {
            at: Default::default(),
            turn: turn.into(),
            kind,
            preview: None,
            text: text.into(),
            started_ms: None,
            elapsed_ms: None,
        }
    }

    fn details_reply(session: &str, rows: Vec<crate::detail::Detail>) -> crate::protocol::Reply {
        crate::protocol::Reply::Details {
            session: session.into(),
            reset: false,
            rows,
        }
    }

    #[test]
    fn missing_details_load_in_batches_and_isolate_stale_replies() {
        use crate::detail::Kind;
        use crate::protocol::Request;

        let mut main = snapshot(
            (0..70)
                .map(|i| turn(&format!("t{i}"), "q", "a", Status::Completed))
                .collect(),
        );
        let mut state = State::default();
        state.snapshot_reset(&main);
        let first = state.take_load(&main).unwrap();
        let Request::Details {
            session,
            agent: None,
            turns,
            focus: None,
        } = &first.request
        else {
            panic!("expected batch details request");
        };
        assert_eq!(session, "sess-1");
        assert_eq!(turns.len(), 64);
        assert_eq!(turns[0], "t0");
        assert!(state.take_load(&main).is_none());

        // An in-flight reply from an old branch/reconnect generation is ignored.
        let mut branch = snapshot(vec![turn("b0", "q", "a", Status::Completed)]);
        branch.id = "sess-2".into();
        state.snapshot_reset(&branch);
        state.finish_load(
            &first,
            &mut branch,
            details_reply("sess-2", vec![detail("t0", Kind::Thinking, "stale")]),
        );
        assert!(!state.transcript.has_details("t0"));

        let second = state.take_load(&branch).unwrap();
        assert!(matches!(
            &second.request,
            Request::Details { session, agent: None, turns, focus: None }
                if session == "sess-2" && turns == &vec!["b0".to_string()]
        ));
        // Rows for turns outside the requested active branch are not rendered.
        state.finish_load(
            &second,
            &mut branch,
            details_reply(
                "sess-2",
                vec![
                    detail("b0", Kind::Thinking, "public"),
                    detail("secret", Kind::Thinking, "private replay"),
                ],
            ),
        );
        assert!(state.transcript.has_details("b0"));
        assert!(!state.transcript.has_details("secret"));
        assert!(state.take_load(&branch).is_none());

        // The remaining six turns of the first snapshot form the next batch.
        state.snapshot_reset(&main);
        let batch = state.take_load(&main).unwrap();
        state.finish_load(&batch, &mut main, details_reply("sess-1", vec![]));
        let Request::Details { turns, .. } = &state.take_load(&main).unwrap().request else {
            panic!("expected next batch");
        };
        assert_eq!(turns.len(), 6);
        assert_eq!(turns[0], "t64");
    }

    #[test]
    fn missing_tool_details_refetch_one_turn_on_expand() {
        use crate::detail::Kind;
        use crate::protocol::{Request, ToolStatus, ToolStep};

        let mut first = turn("t1", "question", "", Status::Completed);
        first.tools.push(ToolStep {
            agent: None,
            at: Default::default(),
            index: 0,
            name: "read".into(),
            status: ToolStatus::Done,
        });
        let mut main = snapshot(vec![first]);
        let mut state = State::default();
        state.snapshot_reset(&main);
        let batch = state.take_load(&main).unwrap();
        assert!(matches!(
            &batch.request,
            Request::Details { turns, focus: None, .. } if turns == &vec!["t1".to_string()]
        ));
        // Long turns may be dropped whole from the batch reply.
        state.finish_load(
            &batch,
            &mut snapshot(vec![]),
            details_reply("sess-1", vec![]),
        );
        assert!(state.take_load(&main).is_none());

        let frame = state.frame(&main, 0, "", 60, 18);
        let row = frame
            .lines
            .iter()
            .position(|line| line.text.contains("read"))
            .expect("tool row");
        let click = Event::Mouse(MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 3,
            row: row as u16,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(state.handle_event(click), Some(Action::Redraw));
        let focus = state.take_load(&main).unwrap();
        assert!(matches!(
            &focus.request,
            Request::Details { session, agent: None, turns, focus: Some(Kind::Call(0)) }
                if session == "sess-1" && turns == &vec!["t1".to_string()]
        ));
        state.finish_load(
            &focus,
            &mut main,
            details_reply("sess-1", vec![detail("t1", Kind::Call(0), "full")]),
        );
        assert!(state.transcript.has_details("t1"));
    }

    #[test]
    fn partially_resident_turn_fetches_missing_tool_details_once() {
        use crate::detail::Kind;
        use crate::protocol::{Request, ToolStatus, ToolStep};

        let mut turn1 = turn("t1", "inspect", "done", Status::Completed);
        for index in 0..2 {
            turn1.tools.push(ToolStep {
                agent: None,
                at: Default::default(),
                index,
                name: "read".into(),
                status: ToolStatus::Done,
            });
        }
        let mut main = snapshot(vec![turn1]);
        let mut state = State::default();
        state.snapshot_reset(&main);
        // Simulate an attach snapshot where only tool 1 survived in memory.
        state.transcript.update(
            false,
            vec![
                detail("t1", Kind::Call(1), r#"{"path":"second.txt"}"#),
                detail("t1", Kind::Result(1), "1\tline"),
            ],
        );
        assert!(state.transcript.has_details("t1"));

        let load = state
            .take_load(&main)
            .expect("partially resident turn must request missing details");
        assert!(matches!(
            &load.request,
            Request::Details { turns, focus: None, .. } if turns == &vec!["t1".to_string()]
        ));
        state.finish_load(
            &load,
            &mut main,
            details_reply(
                "sess-1",
                vec![
                    detail("t1", Kind::Call(0), r#"{"path":"first.txt"}"#),
                    detail("t1", Kind::Result(0), "1\tfirst"),
                    detail("t1", Kind::Call(1), r#"{"path":"second.txt"}"#),
                    detail("t1", Kind::Result(1), "1\tline"),
                ],
            ),
        );
        assert!(state.take_load(&main).is_none());
        let frame = state.frame(&main, 0, "", 80, 20);
        let text = frame
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("read first.txt"), "{text}");
        assert!(text.contains("read second.txt"), "{text}");
    }

    #[test]
    fn child_details_are_scoped_to_the_active_agent() {
        use crate::detail::Kind;
        use crate::protocol::Request;

        let main = snapshot(vec![turn("m1", "q", "a", Status::Completed)]);
        let child = Snapshot {
            id: "agent-1".into(),
            title: "child".into(),
            seq: 1,
            choice: None,
            turns: vec![turn("c1", "q", "a", Status::Completed)],
        };
        let mut state = State::default();
        state.snapshot_reset(&main);
        state.focus = Some("worker".into());
        state.child_view.update(true, vec![]);
        state.child = Some(child.clone());
        let load = state.take_load(&main).unwrap();
        assert!(matches!(
            &load.request,
            Request::Details { agent: Some(agent), turns, focus: None, .. }
                if agent == "agent-1" && turns == &vec!["c1".to_string()]
        ));

        // Switching preview to another agent rejects the old reply.
        let mut other = child.clone();
        other.id = "agent-2".into();
        other.turns = vec![turn("c2", "q", "a", Status::Completed)];
        state.child_view.update(true, vec![]);
        state.child = Some(other);
        state.finish_load(
            &load,
            &mut snapshot(vec![]),
            details_reply("sess-1", vec![detail("c1", Kind::Thinking, "old agent")]),
        );
        assert!(!state.child_view.has_details("c1"));
        assert!(!state.transcript.has_details("c1"));

        let next = state.take_load(&main).unwrap();
        assert!(matches!(
            &next.request,
            Request::Details { agent: Some(agent), turns, .. }
                if agent == "agent-2" && turns == &vec!["c2".to_string()]
        ));
        let mut main_turn = main.clone();
        state.finish_load(
            &next,
            &mut main_turn,
            details_reply("sess-1", vec![detail("c2", Kind::Thinking, "new agent")]),
        );
        assert!(state.child_view.has_details("c2"));
        assert!(!state.transcript.has_details("c2"));
    }

    #[test]
    fn page_up_at_history_top_loads_older_page_without_moving_scroll() {
        use crate::protocol::{Reply, Request};

        let body = "line\n".repeat(20);
        let mut main = snapshot(vec![
            turn("t2", "q2", &body, Status::Completed),
            turn("t3", "q3", &body, Status::Completed),
        ]);
        let mut state = State::default();
        state.snapshot_reset(&main);
        let _ = state.frame(&main, 0, "", 40, 12);
        state.scroll_back = state.max_scroll;
        let before = state.scroll_back;
        assert!(before > 0);
        let event = key(KeyCode::PageUp);
        assert_eq!(state.input(event, &main), Some(Action::Redraw));
        let load = state.take_load(&main).unwrap();
        assert!(matches!(
            &load.request,
            Request::History { session, before: Some(cursor) }
                if session == "sess-1" && cursor == "t2"
        ));
        state.finish_load(
            &load,
            &mut main,
            Reply::History {
                session: "sess-1".into(),
                turns: vec![turn("t1", "q1", &body, Status::Completed)],
            },
        );
        assert_eq!(
            main.turns.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["t1", "t2", "t3"]
        );
        assert_eq!(state.scroll_back, before);
        let _ = state.frame(&main, 0, "", 40, 12);
        assert_eq!(state.scroll_back, before);

        // An empty page stops further PageUp history requests.
        state.scroll_back = state.max_scroll;
        assert_eq!(
            state.input(key(KeyCode::PageUp), &main),
            Some(Action::Redraw)
        );
        let load = state.take_load(&main).unwrap();
        assert!(
            matches!(&load.request, Request::History { before: Some(cursor), .. } if cursor == "t1")
        );
        state.finish_load(
            &load,
            &mut main,
            Reply::History {
                session: "sess-1".into(),
                turns: vec![],
            },
        );
        assert!(!state.has_older);
        assert!(state.input(key(KeyCode::PageUp), &main).is_none());
    }

    #[test]
    fn short_pastes_remain_inline_without_folding() {
        let mut state = State::default();
        let ten_lines = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            state.handle_event(Event::Paste(ten_lines.clone())),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, ten_lines);
        assert!(state.editor.pasted.is_empty());

        state.editor.clear();
        let thousand_chars = "a".repeat(LARGE_PASTE_CHARS);
        assert_eq!(
            state.handle_event(Event::Paste(thousand_chars.clone())),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, thousand_chars);
        assert!(state.editor.pasted.is_empty());

        // More than 10 lines but shorter than its folded label stays inline so
        // expanded_len() >= text.len() always holds.
        state.editor.clear();
        let bare_newlines = "\n".repeat(LARGE_PASTE_LINES + 1);
        assert_eq!(
            state.handle_event(Event::Paste(bare_newlines.clone())),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, bare_newlines);
        assert!(state.editor.pasted.is_empty());
        assert_eq!(state.editor.expanded_len(), state.editor.text.len());
    }

    #[test]
    fn large_and_multiline_pastes_fold_move_delete_and_expand() {
        let png = &crate::raster::test_png();
        let mut state = State::new(0, ThinkingDisplay::default());

        // Multi-line (> 10 lines) paste with CRLF, tabs, and control chars.
        let multiline_raw = (1..=12)
            .map(|i| format!("row\t{i}\x1b[31m"))
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n";
        let multiline_clean = sanitize_input(&multiline_raw);
        state.editor.insert_text("before ");
        assert_eq!(
            state.handle_event(Event::Paste(multiline_raw)),
            Some(Action::Redraw)
        );
        state.editor.insert_text(" after");
        assert_eq!(state.editor.text, "before [Pasted text #1, 12 lines] after");
        assert_eq!(state.editor.pasted.len(), 1);
        assert_eq!(state.editor.pasted[0].id, 1);
        assert_eq!(state.editor.pasted[0].start, "before ".len());
        assert_eq!(
            state.editor.expanded_text(),
            format!("before {multiline_clean} after")
        );
        assert_eq!(
            state.editor.expanded_len(),
            state.editor.expanded_text().len()
        );

        // Atomic Left/Right movement across the folded token.
        let block_start = "before ".len();
        let block_end = block_start + "[Pasted text #1, 12 lines]".len();
        state.editor.cursor = block_end;
        assert_eq!(state.handle_event(key(KeyCode::Left)), Some(Action::Redraw));
        assert_eq!(state.editor.cursor, block_start);
        assert_eq!(
            state.handle_event(key(KeyCode::Right)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.cursor, block_end);

        // Atomic Up/Down snapping: cursor never lands inside a folded block.
        let mut vert = State::new(0, ThinkingDisplay::default());
        vert.editor.insert_text("top line\n");
        let pasted_12 = (1..=12)
            .map(|i| format!("line-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            vert.handle_event(Event::Paste(pasted_12.clone())),
            Some(Action::Redraw)
        );
        vert.editor.insert_text("\nbottom line");
        let v_start = "top line\n".len();
        let v_end = v_start + "[Pasted text #1, 12 lines]".len();
        vert.editor.cursor = 4; // column 4 on "top line"
        assert!(vert.editor.move_down(80));
        assert_eq!(vert.editor.cursor, v_end);
        assert!(vert.editor.move_down(80));
        assert_eq!(vert.editor.cursor, v_end + 1 + 4);
        assert!(vert.editor.move_up(80));
        assert_eq!(vert.editor.cursor, v_start);
        assert!(vert.editor.move_up(80));
        assert_eq!(vert.editor.cursor, 4);

        // Narrow terminal soft-wrapping inside the label also snaps cleanly via vertical_key.
        let mut narrow = State::new(0, ThinkingDisplay::default());
        narrow.handle_event(Event::Paste(pasted_12.clone()));
        assert_eq!(narrow.editor.cursor, "[Pasted text #1, 12 lines]".len());
        assert!(narrow.editor.move_up(10));
        assert_eq!(narrow.editor.cursor, 0);
        assert!(narrow.editor.move_down(10));
        assert_eq!(narrow.editor.cursor, "[Pasted text #1, 12 lines]".len());

        // Atomic Backspace and Delete remove the entire folded block.
        state.editor.cursor = block_end;
        assert_eq!(
            state.handle_event(key(KeyCode::Backspace)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "before  after");
        assert!(state.editor.pasted.is_empty());

        // Paste again (gets #2) and delete from block.start with Delete key.
        assert_eq!(
            state.handle_event(Event::Paste(pasted_12.clone())),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "before [Pasted text #2, 12 lines] after");
        assert_eq!(state.handle_event(key(KeyCode::Left)), Some(Action::Redraw));
        assert_eq!(state.editor.cursor, "before ".len());
        assert_eq!(
            state.handle_event(key(KeyCode::Delete)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "before  after");
        assert!(state.editor.pasted.is_empty());

        // Coexist with [Image #1], [Image #2], delete [Image #1], and submit with images.
        state.editor.clear();
        state
            .add_image(ImageData::from_bytes(png).unwrap(), None)
            .unwrap();
        state
            .add_image(ImageData::from_bytes(png).unwrap(), None)
            .unwrap();
        state.editor.insert_text(" ");
        let large_cjk = "中文代码测试fn main() { println!(\"你好\"); }\n".repeat(1200);
        assert!(large_cjk.len() > 50 * 1024);
        assert_eq!(
            state.handle_event(Event::Paste(large_cjk.clone())),
            Some(Action::Redraw)
        );
        assert_eq!(
            state.editor.text,
            "[Image #1][Image #2] [Pasted text #1, 1200 lines]"
        );
        // Delete [Image #1]; [Image #2] renames to [Image #1] and pasted span stays exact.
        state.editor.cursor = "[Image #1]".len();
        assert_eq!(
            state.handle_event(key(KeyCode::Backspace)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "[Image #1] [Pasted text #1, 1200 lines]");
        assert_eq!(state.editor.pasted[0].start, "[Image #1] ".len());
        match state.handle_event(key(KeyCode::Enter)).unwrap() {
            Action::SubmitWithImages { prompt, images } => {
                assert_eq!(prompt, format!("[Image #1] {large_cjk}"));
                assert_eq!(images.len(), 1);
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert!(state.editor.pasted.is_empty());
        assert_eq!(state.editor.next_paste_id, 0);

        // Single-line large (> 1000 chars) paste uses singular "1 line" and expands on Alt+Enter.
        let one_line = "x".repeat(LARGE_PASTE_CHARS + 50);
        assert_eq!(
            state.handle_event(Event::Paste(one_line.clone())),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "[Pasted text #1, 1 line]");
        let alt_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(
            state.handle_event(alt_enter.clone()),
            Some(Action::Enqueue(one_line.clone()))
        );
        assert!(state.editor.text.is_empty());
        assert!(state.editor.pasted.is_empty());

        // Focused subagent view expands folded paste on both Enter and Alt+Enter.
        state.focus = Some("worker".into());
        assert_eq!(
            state.handle_event(Event::Paste(pasted_12.clone())),
            Some(Action::Redraw)
        );
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit(format!("/agent worker {pasted_12}")))
        );
        assert_eq!(
            state.handle_event(Event::Paste(pasted_12.clone())),
            Some(Action::Redraw)
        );
        assert_eq!(
            state.handle_event(alt_enter),
            Some(Action::Enqueue(format!("/agent worker {pasted_12}")))
        );
        state.focus = None;

        // /draft save with folded paste expands before saving and enforces 256 KiB cap.
        state.editor.insert_text("/draft save ");
        assert_eq!(
            state.handle_event(Event::Paste(pasted_12.clone())),
            Some(Action::Redraw)
        );
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert_eq!(state.pending_draft, Some(DraftCommand::Save(pasted_12)));
        let max_draft = format!("/draft save {}", "z".repeat(MAX_PROMPT_BYTES));
        assert!(parse_draft_command(&max_draft).is_ok());
        let over_draft = format!("/draft save {}", "z".repeat(MAX_PROMPT_BYTES + 1));
        assert_eq!(
            parse_draft_command(&over_draft).unwrap_err(),
            "Draft is too large (256 KiB max)"
        );

        // Whitespace-only folded paste does not submit.
        state.editor.clear();
        let spaces = "    \n".repeat(15);
        assert_eq!(
            state.handle_event(Event::Paste(spaces)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "[Pasted text #1, 15 lines]");
        assert_eq!(state.handle_event(key(KeyCode::Enter)), None);
    }

    #[test]
    fn literal_pasted_label_is_never_expanded() {
        let mut state = State::default();
        let literal = "[Pasted text #1, 12 lines]";
        state.editor.insert_text(literal);
        assert!(state.editor.pasted.is_empty());
        assert_eq!(state.editor.expanded_text(), literal);
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit(literal.to_owned()))
        );

        // Even alongside a real folded paste with the exact same label text,
        // only the registered span expands.
        let real = (1..=12)
            .map(|i| format!("real line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        state.editor.insert_text(literal);
        state.editor.insert_text(" | ");
        assert_eq!(
            state.handle_event(Event::Paste(real.clone())),
            Some(Action::Redraw)
        );
        assert_eq!(
            state.editor.text,
            "[Pasted text #1, 12 lines] | [Pasted text #1, 12 lines]"
        );
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit(format!("{literal} | {real}")))
        );
    }

    #[test]
    fn multiple_folded_pastes_track_spans_and_clip_cleanly_on_overflow() {
        let mut state = State::default();
        let first = (1..=11)
            .map(|i| format!("first-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let second = (1..=13)
            .map(|i| format!("second-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");

        // Paste #1, then move home and paste #2 before #1, plus edits around both.
        assert_eq!(
            state.handle_event(Event::Paste(first.clone())),
            Some(Action::Redraw)
        );
        state.editor.move_home();
        assert_eq!(
            state.handle_event(Event::Paste(second.clone())),
            Some(Action::Redraw)
        );
        state.editor.insert_text(" :: ");
        state.editor.move_home();
        state.editor.insert_text("HEAD ");
        state.editor.move_end();
        state.editor.insert_text(" TAIL");
        assert_eq!(
            state.editor.text,
            "HEAD [Pasted text #2, 13 lines] :: [Pasted text #1, 11 lines] TAIL"
        );
        assert_eq!(
            state.editor.expanded_text(),
            format!("HEAD {second} :: {first} TAIL")
        );
        // Delete " :: " between the two folded blocks and verify spans stay exact.
        let gap_end = "HEAD [Pasted text #2, 13 lines] :: ".len();
        state.editor.cursor = gap_end;
        for _ in 0..4 {
            assert!(state.editor.backspace());
        }
        assert_eq!(
            state.editor.text,
            "HEAD [Pasted text #2, 13 lines][Pasted text #1, 11 lines] TAIL"
        );
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit(format!("HEAD {second}{first} TAIL")))
        );

        // Enforce expanded_len() <= MAX_PROMPT_BYTES across multiple folded pastes,
        // clipping at grapheme boundaries on overflow while still allowing Enter.
        let chunk_a = "A".repeat(150 * 1024);
        assert_eq!(
            state.handle_event(Event::Paste(chunk_a.clone())),
            Some(Action::Redraw)
        );
        assert!(!state.editor.limit_hit);
        assert_eq!(state.editor.expanded_len(), chunk_a.len());
        assert_eq!(state.editor.text, "[Pasted text #1, 1 line]");

        let remaining = MAX_PROMPT_BYTES - chunk_a.len();
        let cjk_overflow = "你".repeat(remaining / 3 + 50);
        assert_eq!(
            state.handle_event(Event::Paste(cjk_overflow)),
            Some(Action::Redraw)
        );
        assert!(state.editor.limit_hit);
        let expected_cjk = "你".repeat(remaining / 3);
        assert_eq!(
            state.editor.expanded_len(),
            chunk_a.len() + expected_cjk.len()
        );
        assert!(state.editor.expanded_len() <= MAX_PROMPT_BYTES);
        assert_eq!(
            state.editor.text,
            "[Pasted text #1, 1 line][Pasted text #2, 1 line]"
        );

        // Submitting the clipped draft with Enter succeeds and clears limit_hit.
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit(format!("{chunk_a}{expected_cjk}")))
        );
        assert!(!state.editor.limit_hit);
        assert!(state.editor.text.is_empty());
        assert!(state.editor.pasted.is_empty());
    }
}
