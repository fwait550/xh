mod agents;
pub(crate) mod auth;
mod chat;
mod compaction;
mod drafts;
mod editor;
mod highlight;
mod input;
mod keymap;
mod kitty;
mod line;
mod loads;
mod markdown;
mod menu;
mod picker;
mod pictures;
mod queue;
mod screen;
mod selection;
#[cfg_attr(not(unix), allow(dead_code))]
mod terminal_image;
mod text;
mod tool_card;
mod transcript;
mod tree;
pub(crate) mod usage;
#[cfg(windows)]
mod windows;

pub(crate) use auth::AuthCommand;
pub(crate) use loads::Load;
pub(crate) use picker::{Pick, Picker};
pub(crate) use screen::ensure_interactive;

use crate::protocol::{ImageData, MAX_PROMPT_BYTES, Snapshot, Status};
use crate::provider::{DisplaySettings, ThinkingDisplay};
use crate::theme::Tone;
use crate::tools::DEFAULT_AGENT_PROFILE;
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, MouseEventKind};
use drafts::{DraftCommand, is_draft_command, parse_draft_command};
use editor::{Editor, PromptHistory, sanitize_input};
use line::Line;
use screen::{
    Frame, Screen, ctrl_char, plain_ctrl_c, plain_key, shifted_ctrl, terminal_size, text_key,
};
use text::{draft_rows, layout_draft, take_head_chars, truncate_line, wrap_plain};

const NO_THINKING: &str = "Thinking enabled · no provider thinking text available yet";
const NO_CALLS: &str = "Tool details enabled · no calls available yet";
const PASTE_HINT: &str = "Clipboard unavailable · paste text in the terminal or use /image PATH";
const MAX_INLINE_CHARS: usize = 256;
const MAX_COMPOSER_LINES: usize = 5;
const SCROLL_STEP: usize = 3;
const EXIT_CONFIRMATION: std::time::Duration = std::time::Duration::from_secs(2);
const ACTIVITY_DOT: &str = "•";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    Submit(String),
    SubmitAgent {
        agent: String,
        prompt: String,
    },
    PasteImage(crate::clipboard::Source),
    SubmitWithImages {
        prompt: String,
        images: Vec<ImageData>,
    },
    Enqueue(String),
    EnqueueAgent {
        agent: String,
        prompt: String,
    },
    EnqueueWithImages {
        prompt: String,
        images: Vec<ImageData>,
    },
    Recall(String),
    New,
    Resume,
    Reload,
    Tree,
    Navigate(u64, String),
    Select(crate::protocol::Choice),
    SetTools(crate::protocol::ToolMode),
    Login(Option<String>),
    Logout(Option<String>),
    Usage(Option<String>),
    Auth(AuthCommand),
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
        let screen = Screen::enter(display.theme)?;
        Ok(Self {
            screen,
            state: State::new(display.padding, display.thinking_display),
            expecting_paste: false,
            saved: Default::default(),
        })
    }

    pub(crate) fn reload_display(&mut self, display: DisplaySettings) {
        self.screen.reload(display.theme);
        self.state
            .reload_display(display.padding, display.thinking_display);
    }

    pub(crate) fn draw(
        &mut self,
        snapshot: &Snapshot,
        connected: usize,
        notice: &str,
    ) -> Result<()> {
        let (width, height) = terminal_size();
        self.state
            .pictures
            .configure(self.screen.kitty_enabled(), self.screen.cell_pixels());
        let frame = self.state.frame(snapshot, connected, notice, width, height);
        self.screen
            .draw_with_draft(frame, &self.state.editor.thumbnails, &self.state.images)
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
                    && (main.running().is_some()
                        || self.state.roster.iter().any(|agent| agent.running));
            let allow_paste = !self.state.pictures.is_open()
                && !self.state.queue.is_open()
                && !self.state.switcher.is_open()
                && self
                    .state
                    .auth
                    .as_ref()
                    .is_none_or(auth::AuthModal::accepts_paste);
            let next = tokio::select! {
                result=self.screen.next_event(allow_paste, Some(transcript))=>result?,
                _=input::wait_until(self.state.exit_until)=>{
                    self.state.exit_until = None;
                    return Ok(Action::Redraw);
                }
                _=input::wait_until(self.state.clear_compaction_at)=>{
                    self.state.clear_compaction_at = None;
                    self.state.compaction.phase = crate::protocol::CompactionPhase::Idle;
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
                                && self.state.auth.is_none()
                                && allow_paste =>
                        {
                            return Ok(Action::PasteImage(crate::clipboard::Source::Clipboard));
                        }
                        Ok(None) => return Ok(self.state.hint("No clipboard text available")),
                        Err(e) => return Ok(self.state.hint(&e.to_string())),
                    }
                }
                input::InputEvent::Offer(offer) => {
                    if allow_paste {
                        let allow_image = self.state.tree.is_none()
                            && self.state.auth.is_none()
                            && self.state.focus.is_none();
                        if self.screen.begin_paste(Some(offer), allow_image)? {
                            self.expecting_paste = true;
                        } else {
                            return Ok(self.state.hint(PASTE_HINT));
                        }
                    }
                    continue;
                }
                input::InputEvent::Image(bytes) => {
                    if !std::mem::take(&mut self.expecting_paste)
                        || self.state.tree.is_some()
                        || self.state.auth.is_some()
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
                input::InputEvent::Picture(image) => {
                    self.state.exit_until = None;
                    self.state.last_escape = None;
                    self.expecting_paste = false;
                    self.state.pictures.toggle(image);
                    return Ok(Action::Redraw);
                }
                input::InputEvent::ThemeChanged | input::InputEvent::KittySupported => {
                    return Ok(Action::Redraw);
                }
                input::InputEvent::ColorScheme { .. } | input::InputEvent::TerminalBg(_) => {
                    continue;
                }
                input::InputEvent::Event(event) => event,
            };
            if self.state.pictures.is_open() {
                if let Some(action) = self.state.input(event, main) {
                    return Ok(action);
                }
                continue;
            }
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
                && shifted_ctrl(*key, 'v')
            {
                self.state.exit_until = None;
                self.state.last_escape = None;
                if self.state.auth.is_some() {
                    if self.screen.input.is_remote() {
                        self.expecting_paste |= self.screen.begin_paste(None, false)?;
                        return Ok(Action::Redraw);
                    }
                    return match crate::clipboard::read_text().await {
                        Ok(Some(text)) => Ok(self
                            .state
                            .input(Event::Paste(text), main)
                            .unwrap_or(Action::Redraw)),
                        Ok(None) => Ok(self.state.hint("No clipboard text available")),
                        Err(e) => Ok(self.state.hint(&e.to_string())),
                    };
                }
                if self.screen.input.is_remote() {
                    self.expecting_paste |=
                        self.screen.begin_paste(None, self.state.focus.is_none())?;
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
                    || self
                        .state
                        .auth
                        .as_ref()
                        .is_some_and(|modal| !modal.accepts_paste())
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
        let auth_providers = std::mem::take(&mut self.state.menu.auth_providers);
        let auth_status_loaded = self.state.menu.auth_status_loaded;
        let provider = self.state.provider.take();
        let generation = self.state.load_generation.wrapping_add(1);
        let mut next = State::new(self.state.padding, self.state.thinking_display);
        next.load_generation = generation;
        let mut state = std::mem::replace(&mut self.state, next);
        self.state.menu.providers = providers;
        self.state.menu.auth_providers = auth_providers;
        self.state.menu.auth_status_loaded = auth_status_loaded;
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
        self.state.menu.set_models(models);
        self.state.workspace = workspace;
        self.state.directory = directory;
    }

    pub(crate) fn set_providers(&mut self, providers: Vec<String>, active: Option<String>) {
        self.state.menu.providers = providers;
        self.state.provider = active.filter(|name| !name.is_empty());
    }
    pub(crate) fn set_available_providers(&mut self, providers: Vec<String>) {
        self.state.menu.providers = providers;
    }
    pub(crate) fn set_auth_providers(&mut self, providers: &[xh_protocol::auth::AuthProviderInfo]) {
        self.state.menu.set_auth_providers(providers);
    }
    pub(crate) fn mark_auth_signed_in(&mut self, provider: &str, signed_in: bool) {
        self.state.menu.mark_auth_signed_in(provider, signed_in);
    }
    pub(crate) fn open_login(
        &mut self,
        active_provider: Option<String>,
        providers: Vec<xh_protocol::auth::AuthProviderInfo>,
        arg: Option<&str>,
    ) -> std::result::Result<Option<auth::AuthCommand>, String> {
        self.state.show_status = false;
        self.state.menu.reset();
        let (modal, cmd) = auth::AuthModal::open_login(active_provider, providers, arg)?;
        self.state.auth = modal;
        Ok(cmd)
    }
    pub(crate) fn open_logout_picker(
        &mut self,
        active_provider: Option<String>,
        providers: Vec<xh_protocol::auth::AuthProviderInfo>,
    ) {
        self.state.show_status = false;
        self.state.menu.reset();
        self.state.auth = Some(auth::AuthModal::logout_picker(active_provider, providers));
    }
    pub(crate) fn apply_auth_flow(
        &mut self,
        flow: xh_protocol::auth::AuthFlowView,
    ) -> Option<String> {
        self.state.show_status = false;
        self.state.menu.reset();
        if let Some(modal) = &mut self.state.auth {
            modal.apply_flow(flow);
        } else {
            self.state.auth = Some(auth::AuthModal::from_flow(flow));
        }
        self.state
            .auth
            .as_mut()
            .and_then(auth::AuthModal::take_auto_open_browser_url)
    }
    pub(crate) fn auth_feedback(&mut self, message: &str) {
        if let Some(modal) = &mut self.state.auth {
            modal.set_feedback(message);
        }
    }
    pub(crate) fn close_auth(&mut self) {
        self.state.auth = None;
    }
    pub(crate) fn open_usage(&mut self, filter: Option<String>) {
        self.state.show_status = false;
        self.state.menu.reset();
        self.state.auth = None;
        self.state.tree = None;
        if let Some(modal) = &mut self.state.usage {
            modal.set_loading(filter);
        } else {
            self.state.usage = Some(usage::UsageModal::loading(filter));
        }
    }
    pub(crate) fn apply_usage_report(&mut self, report: xh_protocol::usage::UsageReport) {
        if let Some(modal) = &mut self.state.usage {
            modal.apply_report(report);
        }
    }
    pub(crate) fn apply_usage_error(&mut self, error: String) {
        if let Some(modal) = &mut self.state.usage {
            modal.apply_error(error);
        }
    }
    pub(crate) fn has_open_usage(&self) -> bool {
        self.state.usage.is_some()
    }
    pub(crate) fn active_auth_poll_id(&self) -> Option<String> {
        self.state
            .auth
            .as_ref()
            .and_then(auth::AuthModal::poll_flow_id)
    }
    pub(crate) fn has_open_auth(&self) -> bool {
        self.state.auth.is_some()
    }
    pub(crate) fn tools_changed(&mut self, workspace: crate::protocol::Workspace) {
        if self.state.focus.is_none() {
            self.state.menu.hint = format!("Mode · {}", workspace.mode.label());
        }
        self.state.workspace = Some(workspace);
        self.state.directory = None;
    }

    pub(crate) fn select(&mut self, choice: &crate::protocol::Choice) {
        if let Some(provider) = &choice.provider {
            self.state.provider = Some(provider.clone());
        }
        self.state.model = Some(choice.model.clone());
        self.state.effort.clone_from(&choice.effort);
        self.state.menu.reset();
    }
    pub(crate) fn show_stats(&mut self, summary: &str) {
        self.state.menu.hint = summary.to_owned();
    }
    pub(crate) fn compaction(&mut self, mut state: crate::protocol::CompactionState) {
        self.state
            .transcript
            .summaries(std::mem::take(&mut state.markers));
        self.state.clear_compaction_at = (state.phase
            == crate::protocol::CompactionPhase::Completed)
            .then(|| std::time::Instant::now() + std::time::Duration::from_secs(2));
        self.state.compaction = state;
    }
    pub(crate) fn retry(&mut self, state: Option<crate::protocol::RetryState>) {
        self.state.retry = state;
    }
    pub(crate) fn set_main_started_at(&mut self, started_at_ms: Option<u64>) {
        self.state.main_started_at_ms = started_at_ms;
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
    pub(crate) fn preview(&mut self, mut snapshot: Snapshot, rows: Vec<crate::detail::Detail>) {
        let fresh = self
            .state
            .child
            .as_ref()
            .is_none_or(|child| child.id != snapshot.id);
        if fresh {
            self.state.child_requested.clear();
            self.state.child_view.drop_focus_requests();
            self.state.child_want_older = false;
            self.state.child_has_older = !snapshot.turns.is_empty();
        } else if let Some(prev) = self.state.child.as_ref()
            && let Some(first_new) = snapshot.turns.first()
            && let Some(pos) = prev.turns.iter().position(|t| t.id == first_new.id)
            && pos > 0
        {
            let mut merged = prev.turns[..pos].to_vec();
            merged.append(&mut snapshot.turns);
            snapshot.turns = merged;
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
        self.state.editor.restore(text);
        self.state.images = images;
    }
}

type Drafts = std::collections::HashMap<Option<String>, (Editor, Vec<ImageData>, usize, usize)>;

pub(crate) fn stats_summary(stats: &crate::metrics::Stats) -> String {
    let limit = stats
        .max_requests
        .map(|cap| format!("/{cap}"))
        .unwrap_or_default();
    let mut summary = format!(
        "requests {}{limit} · tools {} · elapsed {}ms",
        stats.requests, stats.tool_calls, stats.elapsed_ms
    );
    if let Some(rate) = stats.cache_hit_rate() {
        summary.push_str(&format!(" · cache hit {rate:.1}%"));
        if stats.cache_reports < stats.completed_responses() {
            summary.push_str(" (partial)");
        }
    }
    if let Some((phase, usage)) = stats.phases.iter().max_by_key(|(_, s)| s.model_ms)
        && usage.model_ms > 0
    {
        summary.push_str(&format!(
            " · longest {} {}ms",
            phase.label(),
            usage.model_ms
        ));
    }
    summary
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
    auth: Option<auth::AuthModal>,
    usage: Option<usage::UsageModal>,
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
    pictures: pictures::Pictures,
    compaction: crate::protocol::CompactionState,
    clear_compaction_at: Option<std::time::Instant>,
    retry: Option<crate::protocol::RetryState>,
    main_started_at_ms: Option<u64>,
    scroll_back: usize,
    max_scroll: usize,
    jump_hit: Option<(usize, std::ops::Range<usize>)>,
    page: usize,
    pending_draft: Option<DraftCommand>,
    has_older: bool,
    want_older: bool,
    child_has_older: bool,
    child_want_older: bool,
    load_generation: u64,
    load_id: u64,
    inflight_load: Option<u64>,
    main_requested: std::collections::HashSet<String>,
    child_requested: std::collections::HashSet<String>,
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
            auth: None,
            usage: None,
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
            pictures: pictures::Pictures::default(),
            compaction: crate::protocol::CompactionState::idle(),
            clear_compaction_at: None,
            retry: None,
            main_started_at_ms: None,
            scroll_back: 0,
            max_scroll: 0,
            jump_hit: None,
            page: 1,
            pending_draft: None,
            has_older: false,
            want_older: false,
            child_has_older: false,
            child_want_older: false,
            load_generation: 0,
            load_id: 0,
            inflight_load: None,
            main_requested: Default::default(),
            child_requested: Default::default(),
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
        self.switcher.update(&self.roster, &agents);
        let now = agents::now_ms();
        self.menu.live = agents
            .iter()
            .filter(|a| !agents::is_archived(a))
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
        let previous = std::mem::replace(&mut self.roster, agents);
        self.change_focus();
        // A new worker can reuse a closed worker's name in the same update.
        for old in previous {
            if !agents::is_archived(&old)
                && !self
                    .roster
                    .iter()
                    .any(|a| a.name == old.name && a.agent_id == old.agent_id)
            {
                self.drafts.remove(&Some(old.name));
            }
        }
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
            self.child_has_older = false;
            self.child_want_older = false;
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

    fn reload_display(&mut self, padding: usize, thinking_display: ThinkingDisplay) {
        self.padding = padding;
        if self.thinking_display != thinking_display {
            self.thinking_display = thinking_display;
            self.transcript.set_thinking_display(thinking_display);
            self.child_view.set_thinking_display(thinking_display);
        }
    }

    fn horizontal_padding(&self, width: usize) -> usize {
        self.padding.min(width.saturating_sub(12) / 2)
    }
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
mod tests;
