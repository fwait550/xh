//! One mailbox orders every change to a session. No network writer runs here.
use crate::{
    compaction::{self, Plan, SummaryRecord},
    detail::{Detail, Details},
    protocol::{
        Change, Choice, CompactionKind, CompactionMarker, CompactionPhase, CompactionState, Event,
        ImageData, MAX_TURNS, Model, Route, Snapshot, Status, ToolMode, Turn, Workspace,
        strip_leading_image_labels, validate_prompt_with_images,
    },
    provider::{CompactOutput, CompactStream, Output, Provider, SteeredInput, Stream, TurnInput},
    store::{Store, roster::Roster},
};
use anyhow::{Context, Result, bail, ensure};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

const MAX_QUEUED: usize = 32;
const LIVE_BUFFER: usize = 64;

pub(crate) struct Subscription {
    pub reset: watch::Receiver<()>,
    pub providers: Vec<String>,
    pub choice: Option<Choice>,
    pub models: Vec<Model>,
    pub workspace: Option<Workspace>,
    pub directory: Option<std::path::PathBuf>,
    pub snapshot: Option<Snapshot>,
    pub replay: Vec<Event>,
    pub seq: u64,
    pub events: broadcast::Receiver<Event>,
    pub details: Vec<Detail>,
    pub updates: broadcast::Receiver<Detail>,
    pub compaction: CompactionState,
    pub compaction_updates: broadcast::Receiver<CompactionState>,
    pub retry: Option<crate::protocol::RetryState>,
    pub retry_updates: broadcast::Receiver<Option<crate::protocol::RetryState>>,
    pub running_started_at_ms: Option<u64>,
}

type Answer<T> = oneshot::Sender<Result<T>>;
enum Command {
    Navigate(u64, String, Answer<Option<String>>),
    Select(Choice, Answer<Choice>),
    RefreshModels(Provider, Answer<()>),
    SetTools(u64, ToolMode, Answer<Workspace>),
    Submit(
        String,
        Option<String>,
        String,
        Vec<ImageData>,
        Option<u32>,
        Answer<Turn>,
    ),
    Steer(String, Option<String>, String, Vec<ImageData>, Answer<()>),
    Withdraw(String, String, Answer<Vec<ImageData>>),
    Cancel(String, Answer<Turn>),
    Compact(Answer<CompactionState>),
    CancelCompaction(Answer<CompactionState>),
    Watch(Option<u64>, bool, Answer<Subscription>),
    TreeThoughts(Answer<Vec<Detail>>),
    Stats(String, Answer<Option<Box<crate::metrics::Stats>>>),
    Shutdown(oneshot::Sender<()>),
}

#[derive(Clone)]
pub(crate) struct Session {
    pub roster: Roster,
    tx: mpsc::Sender<Command>,
    busy: Arc<AtomicBool>,
}

impl Session {
    pub async fn start(
        store: Store,
        id: String,
        provider: Provider,
        shells: crate::tools::shell::Shells,
    ) -> Result<Self> {
        let (route, workspace, directory) = store.binding(&id).await?;
        let provider = provider.for_route(route.as_ref()).unwrap_or(provider);
        let state = store.load(&id).await?;
        let details = store.load_previews(&id).await;
        let (tx, rx) = mpsc::channel(32);
        let busy = Arc::new(AtomicBool::new(has_work(&state)));
        let roster = Roster::load(&store, &id).await?;
        let (compaction_tx, _) = broadcast::channel(LIVE_BUFFER);
        let (retry_tx, _) = broadcast::channel(LIVE_BUFFER);
        let mut actor = Actor {
            reset: watch::channel(()).0,
            roster: roster.clone(),
            shells,
            workspace,
            directory,
            route,
            provider,
            store,
            state,
            busy: busy.clone(),
            events: broadcast::channel(LIVE_BUFFER).0,
            updates: broadcast::channel(LIVE_BUFFER).0,
            compaction: CompactionState::idle(),
            compaction_tx,
            retry: None,
            retry_tx,
            running_started_at_ms: None,
            job: None,
            rolling_cancel: None,
            next_job: 1,
            auto_last_attempt: None,
            auto_last_turn: None,
            details,
            recalled: Vec::new(),
        };
        // The registry grants a single owner. Any running turn predates this
        // owner, whether the daemon crashed or the previous actor failed.
        if let Some(turn) = actor.state.running() {
            actor
                .interrupt(turn.id.clone(), "Service restarted during this turn")
                .await?;
        }
        actor.compaction = actor.restored_usage().await?;
        tokio::spawn(async move {
            if let Err(error) = actor.run(rx).await {
                eprintln!("session {id} stopped: {error}");
            }
        });
        Ok(Self { roster, tx, busy })
    }

    async fn call<T>(&self, make: impl FnOnce(Answer<T>) -> Command) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(make(tx))
            .await
            .map_err(|_| anyhow::anyhow!("session offline"))?;
        rx.await
            .context("session stopped before acknowledging the request")?
    }

    pub async fn navigate(&self, seq: u64, target: String) -> Result<Option<String>> {
        self.call(|reply| Command::Navigate(seq, target, reply))
            .await
    }
    pub async fn set_tools(&self, seq: u64, mode: ToolMode) -> Result<Workspace> {
        self.call(|reply| Command::SetTools(seq, mode, reply)).await
    }

    pub async fn refresh_models(&self, provider: Provider) -> Result<()> {
        self.call(|reply| Command::RefreshModels(provider, reply))
            .await
    }

    pub async fn select(&self, choice: Choice) -> Result<Choice> {
        self.call(|reply| Command::Select(choice, reply)).await
    }

    pub async fn steer(
        &self,
        id: String,
        agent: Option<String>,
        prompt: String,
        images: Vec<ImageData>,
    ) -> Result<()> {
        self.call(|reply| Command::Steer(id, agent, prompt, images, reply))
            .await
    }
    #[cfg(test)]
    pub async fn submit(&self, id: String, prompt: String) -> Result<Turn> {
        self.submit_images(id, None, prompt, Vec::new(), None).await
    }
    pub async fn submit_images(
        &self,
        id: String,
        agent: Option<String>,
        prompt: String,
        images: Vec<ImageData>,
        max_requests: Option<u32>,
    ) -> Result<Turn> {
        self.call(|reply| Command::Submit(id, agent, prompt, images, max_requests, reply))
            .await
    }

    pub async fn withdraw(&self, id: String, operation: String) -> Result<Vec<ImageData>> {
        self.call(|reply| Command::Withdraw(id, operation, reply))
            .await
    }

    pub async fn cancel(&self, id: String) -> Result<Turn> {
        self.call(|reply| Command::Cancel(id, reply)).await
    }

    pub async fn compact(&self) -> Result<CompactionState> {
        self.call(Command::Compact).await
    }

    pub async fn cancel_compaction(&self) -> Result<CompactionState> {
        self.call(Command::CancelCompaction).await
    }

    pub async fn subscribe(&self, after: Option<u64>, interactive: bool) -> Result<Subscription> {
        self.call(|reply| Command::Watch(after, interactive, reply))
            .await
    }

    pub async fn tree_thoughts(&self) -> Result<Vec<Detail>> {
        self.call(Command::TreeThoughts).await
    }

    pub async fn live_stats(&self, id: String) -> Result<Option<Box<crate::metrics::Stats>>> {
        self.call(|reply| Command::Stats(id, reply)).await
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub fn is_busy(&self) -> bool {
        // A worker exiting on a database error does not clear durable work.
        self.busy.load(Ordering::Acquire)
    }

    pub async fn shutdown(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Command::Shutdown(tx)).await.is_ok() {
            let _ = rx.await;
        }
        self.busy.store(false, Ordering::Release);
    }
}

struct Actor {
    reset: watch::Sender<()>,
    roster: Roster,
    shells: crate::tools::shell::Shells,
    workspace: Option<Workspace>,
    directory: Option<std::path::PathBuf>,
    provider: Provider,
    route: Option<Route>,
    store: Store,
    state: Snapshot,
    busy: Arc<AtomicBool>,
    events: broadcast::Sender<Event>,
    details: Details,
    updates: broadcast::Sender<Detail>,
    recalled: Vec<(String, String, Vec<ImageData>)>,
    compaction: CompactionState,
    compaction_tx: broadcast::Sender<CompactionState>,
    retry: Option<crate::protocol::RetryState>,
    retry_tx: broadcast::Sender<Option<crate::protocol::RetryState>>,
    running_started_at_ms: Option<u64>,
    job: Option<CompactionJob>,
    rolling_cancel: Option<oneshot::Sender<()>>,
    next_job: u64,
    auto_last_attempt: Option<usize>,
    auto_last_turn: Option<String>,
}

struct CompactionJob {
    id: u64,
    stream: CompactStream,
    cutoff: String,
    covered_turns: usize,
    retained_tokens: u64,
    estimated_for: Option<String>,
    model: String,
    automatic: bool,
}

async fn next_compaction(job: &mut Option<CompactionJob>) -> (u64, CompactOutput) {
    let Some(job) = job else {
        return std::future::pending().await;
    };
    let id = job.id;
    (id, job.stream.recv().await)
}

fn has_work(state: &Snapshot) -> bool {
    state.turns.iter().any(|turn| !turn.status.is_finished())
}

fn first_command(prompt: &str) -> Option<&str> {
    strip_leading_image_labels(prompt).split_whitespace().next()
}

impl Actor {
    fn refresh_busy(&self) {
        self.busy.store(
            has_work(&self.state) || self.job.is_some(),
            Ordering::Release,
        );
    }

    async fn restored_usage(&self) -> Result<CompactionState> {
        let after_tokens = self.store.compacted_usage(&self.state.id).await?;
        let estimated_for = after_tokens.and_then(|_| {
            self.state
                .turns
                .iter()
                .rev()
                .find(|turn| turn.status.is_finished())
                .map(|turn| turn.id.clone())
        });
        Ok(CompactionState {
            markers: self.store.compaction_markers(&self.state.id).await?,
            after_tokens,
            estimated_for,
            ..Default::default()
        })
    }

    fn record_marker(&mut self, marker: CompactionMarker) {
        let markers = &mut self.compaction.markers;
        if marker.kind != CompactionKind::Rolling {
            markers.retain(|m| m.turn != marker.turn || m.kind == CompactionKind::Rolling);
        }
        markers.push(marker);
        if markers.len() > crate::protocol::MAX_COMPACTION_MARKERS {
            markers.remove(0);
        }
    }

    fn set_compaction(&mut self, mut state: CompactionState) {
        state.markers = std::mem::take(&mut self.compaction.markers);
        let now = crate::store::feed::now_ms();
        if !state.is_active() {
            self.rolling_cancel = None;
        }
        if state.phase == CompactionPhase::Preparing {
            state.started_at_ms = now;
        } else if self.compaction.is_active() && state.phase != CompactionPhase::Idle {
            state.started_at_ms = self.compaction.started_at_ms;
            state.before_tokens = self.compaction.before_tokens;
            if !state.is_active() {
                state.elapsed_ms = state
                    .started_at_ms
                    .zip(now)
                    .map(|(start, end)| end.saturating_sub(start));
            }
        }
        self.compaction = state.clone();
        // Progress is ephemeral. No receiver is normal when no terminal is open.
        let _ = self.compaction_tx.send(state);
    }

    fn active_provider(&self) -> Option<&str> {
        self.state
            .choice
            .as_ref()
            .and_then(|choice| choice.provider.as_deref())
            .or_else(|| self.route.as_ref().map(|route| route.provider.as_str()))
    }

    fn active_model(&self) -> &str {
        self.state
            .choice
            .as_ref()
            .map(|choice| choice.model.as_str())
            .or_else(|| self.route.as_ref().map(|route| route.model.as_str()))
            .unwrap_or_default()
    }

    async fn publish(&mut self, change: Change) -> Result<()> {
        self.publish_turn(change, Vec::new(), None).await
    }

    async fn publish_images(
        &mut self,
        change: Change,
        images: Vec<(String, Vec<u8>)>,
    ) -> Result<()> {
        self.publish_turn(change, images, None).await
    }

    async fn publish_turn(
        &mut self,
        change: Change,
        images: Vec<(String, Vec<u8>)>,
        execution: Option<crate::store::execution::TurnExecution>,
    ) -> Result<()> {
        let event = Event {
            seq: self.state.seq.checked_add(1).context("sequence overflow")?,
            change,
        };
        // Only an explicit selection can replace a missing or stale binding.
        let rebind = self.provider.route().filter(|route| {
            matches!(event.change, Change::Selected { .. }) && self.route.as_ref() != Some(route)
        });
        self.store
            .append_turn(&self.state.id, &event, images, execution, rebind.cloned())
            .await?;
        if let Some(route) = rebind {
            self.route = Some(route.clone());
        }
        self.state.apply(&event)?;
        if matches!(event.change, Change::Finished { .. })
            && let Some(dir) = self.store.archive_dir()
        {
            let dir = dir.to_owned();
            tokio::spawn(async move { crate::web::push::notify(&dir).await });
        }
        if let Change::Finished {
            id,
            status: Status::Cancelled | Status::Interrupted,
            ..
        } = &event.change
        {
            self.roster.refresh_after_interrupt(id).await?;
        }
        let boundary = match &event.change {
            Change::Delta { id, .. } | Change::Guided { id, .. } => Some((id, false)),
            Change::Tool { id, step } if step.status == crate::protocol::ToolStatus::Running => {
                Some((id, false))
            }
            Change::Finished { id, .. } => Some((id, true)),
            _ => None,
        };
        if let Some((id, finished)) = boundary {
            for detail in self
                .details
                .close_activity(id, finished, crate::store::feed::now_ms())
            {
                let _ = self.updates.send(detail);
            }
            if finished {
                self.store
                    .save_previews(&self.state.id, id, &self.details)
                    .await;
            }
        }
        self.refresh_busy();
        // The picker follows lifecycle changes without refreshing for each token.
        if !matches!(
            event.change,
            Change::Delta { .. } | Change::Tool { .. } | Change::Usage { .. }
        ) {
            self.store.list_changes.send_replace(());
        }
        // No receivers is normal when the last terminal has left.
        let _ = self.events.send(event);
        Ok(())
    }

    async fn navigate(&mut self, seq: u64, target: String) -> Result<Option<String>> {
        ensure!(
            !has_work(&self.state) && self.job.is_none(),
            "wait for running and queued tasks before switching branches"
        );
        let (state, draft) = self
            .store
            .navigate(self.state.id.clone(), seq, target)
            .await?;
        self.state = state;
        self.auto_last_attempt = None;
        let mut restored = self.restored_usage().await?;
        self.compaction.markers = std::mem::take(&mut restored.markers);
        self.set_compaction(restored);
        self.reset.send_replace(());
        self.store.list_changes.send_replace(());
        Ok(draft)
    }
    async fn set_tools(&mut self, seq: u64, mode: ToolMode) -> Result<Workspace> {
        self.provider.bound(self.route.as_ref())?;
        ensure!(
            ToolMode::CHOICES.contains(&mode),
            "Choose read, edit or full"
        );
        ensure!(
            !has_work(&self.state) && self.job.is_none(),
            "Wait for running and queued tasks before changing mode"
        );
        ensure!(
            self.state.seq == seq,
            "Session changed. Check /status and retry /mode"
        );
        // The client can only name a mode. Never rebind an existing workspace
        // or infer a directory from whichever terminal launched the service.
        let workspace = if let Some(current) = &self.workspace {
            current.verify()?;
            if current.mode == mode {
                return Ok(current.clone());
            }
            let mut next = current.clone();
            next.mode = mode;
            next
        } else {
            let root = self
                .directory
                .clone()
                .context("Session has no project directory. Start a new session here")?;
            Workspace::at(root, mode)?
        };
        self.publish(Change::ToolsChanged {
            workspace: workspace.clone(),
        })
        .await?;
        self.workspace = Some(workspace.clone());
        self.directory = None;
        Ok(workspace)
    }

    async fn select(&mut self, choice: Choice) -> Result<Choice> {
        let choice = self.provider.resolve_choice(&choice)?;
        let rebind = self.provider.route() != self.route.as_ref();
        ensure!(
            !rebind || (!has_work(&self.state) && self.job.is_none()),
            "Wait for running and queued tasks before changing the session provider"
        );
        if rebind || self.state.choice.as_ref() != Some(&choice) {
            self.publish(Change::Selected {
                choice: choice.clone(),
            })
            .await?;
        }
        Ok(choice)
    }

    async fn submit(
        &mut self,
        id: String,
        agent: Option<String>,
        prompt: String,
        images: Vec<ImageData>,
        requested: Option<u32>,
    ) -> Result<Turn> {
        self.submit_with_mode(id, agent, prompt, images, requested, false)
            .await
    }

    async fn same_turn_images(&self, id: &str, decoded: &[(String, Vec<u8>)]) -> Result<bool> {
        Ok(
            match self.store.turn_image_digest(&self.state.id, id).await? {
                Some(stored) => stored == crate::store::image_digest(decoded),
                // Legacy records may still hold queued payloads but no digest.
                None => {
                    let pending = self.store.pending_images(&self.state.id, id).await?;
                    let count = self.store.turn_image_count(&self.state.id, id).await?;
                    count == pending.len()
                        && pending.len() == decoded.len()
                        && pending.iter().zip(decoded).all(|(image, (mime, bytes))| {
                            image.mime == *mime
                                && image.decode().is_ok_and(|(detected, data)| {
                                    detected == *mime && data == *bytes
                                })
                        })
                }
            },
        )
    }

    async fn submit_with_mode(
        &mut self,
        id: String,
        agent: Option<String>,
        prompt: String,
        images: Vec<ImageData>,
        requested: Option<u32>,
        steering: bool,
    ) -> Result<Turn> {
        let max_requests = self
            .provider
            .target(self.route.as_ref(), self.state.choice.as_ref())?
            .request_limit(requested);
        ensure!(max_requests != Some(0), "max_requests must be positive");
        if let Some(name) = agent.as_deref() {
            ensure!(images.is_empty(), "Images are not supported in agent view");
            crate::protocol::validate_id(name)?;
        }
        let prompt = validate_prompt_with_images(&prompt, images.len())?;
        let decoded = images
            .iter()
            .map(ImageData::decode)
            .collect::<Result<Vec<_>>>()?;
        if let Some(existing) = self.store.turn(&self.state.id, &id).await? {
            ensure!(
                existing.prompt == prompt && existing.agent == agent,
                "request ID already used with another prompt"
            );
            ensure!(
                requested.is_none() || existing.max_requests == max_requests,
                "request ID already used with another request budget"
            );
            ensure!(
                self.same_turn_images(&id, &decoded).await?,
                "request ID already used with another prompt"
            );
            return Ok(existing);
        }
        if let Some(workspace) = &self.workspace {
            workspace.verify()?;
        }
        let turns = &self.state.turns;
        ensure!(
            turns.iter().filter(|t| t.status == Status::Queued).count() < MAX_QUEUED,
            "session queue full"
        );
        // Even repeated submit/cancel pairs must never evict an active turn
        // from the window restored from disk or sent to a new client.
        ensure!(
            turns.len() < MAX_TURNS || turns[0].status.is_finished(),
            "session window full, wait for the active turn"
        );
        self.publish_images(
            Change::Queued {
                id,
                agent,
                prompt,
                max_requests,
                steering: steering && self.state.running().is_some(),
            },
            decoded,
        )
        .await?;
        self.state
            .turns
            .last()
            .cloned()
            .context("queued turn missing")
    }

    async fn steer(
        &mut self,
        active: Option<&mut Stream>,
        id: String,
        agent: Option<String>,
        prompt: String,
        images: Vec<ImageData>,
    ) -> Result<()> {
        self.provider.bound(self.route.as_ref())?;
        if let Some(name) = agent.as_deref() {
            ensure!(images.is_empty(), "Images are not supported in agent view");
            crate::protocol::validate_id(name)?;
        }
        let normalized = validate_prompt_with_images(&prompt, images.len())?;
        let decoded = images
            .iter()
            .map(ImageData::decode)
            .collect::<Result<Vec<_>>>()?;
        if agent.is_none() && self.store.guided(&self.state.id, &id, &normalized).await? {
            return Ok(());
        }
        if let Some(turn) = self.state.turns.iter().find(|t| t.id == id) {
            ensure!(
                turn.prompt == normalized
                    && turn.agent == agent
                    && self.same_turn_images(&id, &decoded).await?,
                "request ID already used with another prompt"
            );
            return Ok(());
        }
        if let Some(name) = agent {
            let operation = format!("agent:{name}:{normalized}");
            if let Some(existing) = self.store.input_receipt(&self.state.id, &id).await? {
                ensure!(
                    existing == operation,
                    "request ID already used with another prompt"
                );
                return Ok(());
            }
            if let Some(stream) = active
                && self.state.running().is_some()
            {
                match stream
                    .direct_agent(id.clone(), name.clone(), normalized.clone())
                    .await?
                {
                    crate::provider::DirectOutcome::Delivered => {
                        self.store
                            .record_input_receipt(&self.state.id, &id, &operation)
                            .await?;
                        return Ok(());
                    }
                    crate::provider::DirectOutcome::TurnEnded => (),
                }
            }
            self.submit_with_mode(id, Some(name), normalized, images, None, false)
                .await?;
            return Ok(());
        }
        if first_command(&normalized) == Some("/agent") {
            ensure!(images.is_empty(), "Images are not supported in agent view");
            let operation = format!("agent:{normalized}");
            if let Some(existing) = self.store.input_receipt(&self.state.id, &id).await? {
                ensure!(
                    existing == operation,
                    "request ID already used with another prompt"
                );
                return Ok(());
            }
            let mut words = strip_leading_image_labels(&normalized)
                .trim()
                .splitn(2, char::is_whitespace);
            let _command = words.next().unwrap_or_default();
            let mut rest = words
                .next()
                .unwrap_or_default()
                .trim()
                .splitn(2, char::is_whitespace);
            let name = rest.next().unwrap_or_default();
            let task = rest.next().unwrap_or_default().trim();
            ensure!(
                !name.is_empty() && !task.is_empty(),
                "usage: /agent NAME TASK"
            );
            crate::protocol::validate_id(name)?;
            if let Some(stream) = active
                && self.state.running().is_some()
            {
                match stream
                    .direct_agent(id.clone(), name.to_owned(), task.to_owned())
                    .await?
                {
                    crate::provider::DirectOutcome::Delivered => {
                        self.store
                            .record_input_receipt(&self.state.id, &id, &operation)
                            .await?;
                        return Ok(());
                    }
                    crate::provider::DirectOutcome::TurnEnded => (),
                }
            }
            self.submit_with_mode(id, None, normalized, images, None, false)
                .await?;
            return Ok(());
        }
        if !images.is_empty() {
            let choice = self
                .state
                .running()
                .and_then(|t| t.choice.as_ref())
                .or(self.state.choice.as_ref());
            let target = self.provider.target(self.route.as_ref(), choice)?;
            ensure!(
                target.supports_vision(),
                "Selected model does not support images"
            );
        }
        let stream = active;
        if let (Some(current), Some(st)) = (self.state.running(), stream.as_ref()) {
            ensure!(
                current.guidance.len() + st.pending.len() < 64
                    && current
                        .guidance
                        .iter()
                        .map(|g| g.prompt.len())
                        .sum::<usize>()
                        + self
                            .state
                            .turns
                            .iter()
                            .filter(|t| st.pending.contains(&t.id))
                            .map(|t| t.prompt.len())
                            .sum::<usize>()
                        + normalized.len()
                        <= 64 * 1024,
                "Current turn has too many updates. Use Alt+Enter to queue a new turn"
            );
        }
        let steering = stream.is_some() && self.state.running().is_some();
        let accepted = self
            .submit_with_mode(id.clone(), None, normalized, images, None, steering)
            .await?;
        if accepted.status == Status::Queued
            && let Some(stream) = stream
        {
            stream.offer(id);
        }
        Ok(())
    }
    // Until the model takes an update, it is an ordinary durable queue entry.
    // A crash before the handoff leaves it runnable. The transaction that
    // moves it into the running turn also prevents a second submission.
    async fn take_input(&mut self, stream: &mut Stream) -> Result<(Vec<SteeredInput>, String)> {
        let mut messages = vec![];
        for id in stream.drain() {
            let Some(queued) = self
                .state
                .turns
                .iter()
                .find(|t| t.id == id && t.status == Status::Queued)
            else {
                continue;
            };
            let current = self.state.running().context("turn ended")?;
            let expected = self.store.turn_image_count(&self.state.id, &id).await?;
            let images = self.store.pending_images(&self.state.id, &id).await?;
            ensure!(
                images.len() == expected,
                "Images for this message are no longer available"
            );
            let guidance = crate::protocol::Guidance {
                id,
                prompt: queued.prompt.clone(),
                at: crate::protocol::Anchor {
                    offset: current.output.len(),
                    seq: self.state.seq,
                },
            };
            self.publish(Change::Guided {
                id: current.id.clone(),
                input: guidance.clone(),
            })
            .await?;
            messages.push(SteeredInput { guidance, images });
        }
        Ok((
            messages,
            self.state.running().context("turn ended")?.output.clone(),
        ))
    }
    async fn withdraw(&mut self, id: String, operation: String) -> Result<Vec<ImageData>> {
        if self
            .state
            .turns
            .iter()
            .any(|t| t.id == id && t.status == Status::Queued)
        {
            let expected = self.store.turn_image_count(&self.state.id, &id).await?;
            let images = self.store.pending_images(&self.state.id, &id).await?;
            ensure!(
                images.len() == expected,
                "Images for this message are no longer available"
            );
            self.publish(Change::Withdrawn {
                id: id.clone(),
                operation: operation.clone(),
            })
            .await?;
            self.recalled.push((id, operation, images.clone()));
            if self.recalled.len() > 8 {
                self.recalled.remove(0);
            }
            return Ok(images);
        }
        // A retry after a lost acknowledgement must refer to the same operation.
        ensure!(
            self.store
                .withdrawn(&self.state.id, &id, &operation)
                .await?,
            "Message is no longer queued"
        );
        let expected = self.store.turn_image_count(&self.state.id, &id).await?;
        let images = self
            .recalled
            .iter()
            .rev()
            .find(|(turn, op, _)| turn == &id && op == &operation)
            .map(|(_, _, images)| images.clone())
            .unwrap_or_default();
        ensure!(
            expected == images.len(),
            "Recalled images expired. Paste them again."
        );
        Ok(images)
    }

    async fn cancel(&mut self, id: String, active: &mut Option<Stream>) -> Result<Turn> {
        let mut turn = self
            .store
            .turn(&self.state.id, &id)
            .await?
            .context("unknown turn")?;
        if !turn.status.is_finished() {
            let mut partial_execution = None;
            if turn.status == Status::Running {
                turn.stats = active.as_ref().map(Stream::stats);
                let current_output = self
                    .state
                    .running()
                    .map(|t| t.output.clone())
                    .unwrap_or_default();
                // Drop the tool future and notify its workers before viewers
                // can observe a cancelled turn, then preserve completed steps.
                partial_execution = Stream::stop_and_snapshot(active, &current_output).await;
            }
            self.publish_turn(
                Change::Finished {
                    id,
                    status: Status::Cancelled,
                    stats: turn.stats.clone(),
                    error: None,
                },
                Vec::new(),
                partial_execution,
            )
            .await?;
            turn.status = Status::Cancelled;
            turn.close_tools();
        }
        Ok(turn)
    }

    async fn start_compaction(&mut self, automatic: bool) -> Result<bool> {
        ensure!(self.job.is_none(), "Compaction already running");
        let target = self
            .provider
            .target(self.route.as_ref(), self.state.choice.as_ref())?;
        if automatic {
            // Queued turns wait behind an automatic compaction; only a running
            // turn prevents evaluating usage after the previous completion.
            if self.state.running().is_some() {
                return Ok(false);
            }
        } else if has_work(&self.state) {
            bail!("wait for running and queued tasks before compacting");
        }
        let context = self.store.branch_context(&self.state.id).await?;
        let completed = context.completed_count();
        let last = context.last_replayable_id();
        let window = self.context_window();
        let usage = last
            .and_then(|id| {
                if self.compaction.estimated_for.as_deref() == Some(id) {
                    self.compaction.after_tokens
                } else {
                    context
                        .turns
                        .iter()
                        .rev()
                        .find(|turn| turn.id == id)?
                        .context_tokens
                }
            })
            .unwrap_or_else(|| {
                context.retained_tokens(
                    context.summary.as_ref().map(|s| s.summary.as_str()),
                    context.uncompressed_count(),
                )
            });
        if automatic && !compaction::should_auto_compact(Some(usage), window) {
            return Ok(false);
        }
        if automatic && !context.urgent() {
            if let Some(last) = self.auto_last_attempt
                && completed.saturating_sub(last) < compaction::AUTO_MIN_NEW_TURNS
            {
                return Ok(false);
            }
            if context.summary.is_some()
                && context
                    .uncompressed_count()
                    .saturating_sub(compaction::KEEP_RECENT_TURNS)
                    < compaction::AUTO_MIN_NEW_TURNS
            {
                return Ok(false);
            }
        }
        let plan = match compaction::plan(&context, automatic, Some(usage), window) {
            Plan::Ready(plan) => plan,
            Plan::NothingToCompact => {
                if automatic {
                    return Ok(false);
                }
                bail!("Not enough conversation to compact");
            }
            Plan::AlreadyCompacted => {
                if automatic {
                    return Ok(false);
                }
                bail!("Conversation is already compacted");
            }
        };
        // Even an empty summary could not reclaim space from the retained suffix.
        let retained_tokens = context.retained_tokens(None, plan.retained);
        if automatic && retained_tokens >= usage {
            return Ok(false);
        }
        let model = self.active_model().to_owned();
        let stream = target.start_compaction(plan.previous_summary, plan.chunks);
        let id = self.next_job;
        self.next_job = self.next_job.wrapping_add(1).max(1);
        self.job = Some(CompactionJob {
            id,
            stream,
            cutoff: plan.cutoff,
            covered_turns: plan.covered_turns,
            retained_tokens,
            estimated_for: last.map(str::to_owned),
            model,
            automatic,
        });
        if automatic {
            self.auto_last_attempt = Some(completed);
        }
        self.set_compaction(CompactionState {
            started_at_ms: None,
            phase: CompactionPhase::Preparing,
            percent: compaction::PROGRESS_PREPARING,
            automatic,
            message: None,
            before_tokens: Some(usage),
            ..Default::default()
        });
        self.refresh_busy();
        Ok(true)
    }

    async fn handle_compaction_output(&mut self, id: u64, output: CompactOutput) -> Result<()> {
        if self.job.as_ref().is_none_or(|job| job.id != id) {
            return Ok(());
        }
        match output {
            CompactOutput::Progress {
                percent,
                completed,
                total,
            } => {
                self.set_compaction(CompactionState {
                    phase: CompactionPhase::Summarizing,
                    percent: percent.min(99).max(self.compaction.percent),
                    message: Some(if total == 1 {
                        "1 part".into()
                    } else {
                        format!("{completed}/{total} parts")
                    }),
                    ..self.compaction.clone()
                });
            }
            CompactOutput::Finished(result) => {
                let Some(job) = self.job.take() else {
                    return Ok(());
                };
                let result = result.and_then(|summary| {
                    let after = job
                        .retained_tokens
                        .saturating_add(compaction::estimate_context_tokens(Some(&summary), &[]));
                    if job.automatic && self.compaction.before_tokens.is_some_and(|n| after >= n) {
                        return Err("Summary did not reduce the active context".into());
                    }
                    Ok((summary, after))
                });
                match result {
                    Ok((summary, after)) => {
                        self.set_compaction(CompactionState {
                            started_at_ms: None,
                            phase: CompactionPhase::Saving,
                            percent: compaction::PROGRESS_SAVING,
                            automatic: job.automatic,
                            message: None,
                            ..Default::default()
                        });
                        let record = SummaryRecord {
                            cutoff: job.cutoff,
                            summary,
                            model: job.model,
                            covered_turns: job.covered_turns,
                        };
                        match self
                            .store
                            .persist_summary(
                                &self.state.id,
                                record,
                                job.automatic,
                                self.compaction.before_tokens,
                                Some(after),
                            )
                            .await
                        {
                            Ok(marker) => {
                                self.record_marker(marker);
                                self.set_compaction(CompactionState {
                                    started_at_ms: None,
                                    phase: CompactionPhase::Completed,
                                    percent: compaction::PROGRESS_COMPLETE,
                                    automatic: job.automatic,
                                    message: None,
                                    after_tokens: Some(after),
                                    estimated_for: job.estimated_for,
                                    ..Default::default()
                                });
                            }
                            Err(error) => self.set_compaction(CompactionState {
                                started_at_ms: None,
                                phase: CompactionPhase::Failed,
                                percent: compaction::PROGRESS_SAVING,
                                automatic: job.automatic,
                                message: Some(error.to_string()),
                                ..Default::default()
                            }),
                        }
                    }
                    Err(error) => {
                        self.set_compaction(CompactionState {
                            started_at_ms: None,
                            phase: CompactionPhase::Failed,
                            percent: self.compaction.percent,
                            automatic: job.automatic,
                            message: Some(error),
                            ..Default::default()
                        });
                    }
                }
                self.refresh_busy();
            }
        }
        Ok(())
    }

    async fn cancel_compaction(&mut self) -> Result<CompactionState> {
        if let Some(cancel) = self.rolling_cancel.take() {
            let _ = cancel.send(());
            self.set_compaction(CompactionState {
                phase: CompactionPhase::Cancelled,
                message: None,
                ..self.compaction.clone()
            });
            return Ok(self.compaction.clone());
        }
        let Some(job) = self.job.take() else {
            bail!("No compaction is running");
        };
        let automatic = job.automatic;
        let percent = self.compaction.percent;
        job.stream.stop().await;
        self.set_compaction(CompactionState {
            started_at_ms: None,
            phase: CompactionPhase::Cancelled,
            percent,
            automatic,
            message: None,
            ..Default::default()
        });
        self.refresh_busy();
        Ok(self.compaction.clone())
    }

    fn context_window(&self) -> Option<u64> {
        let model = self.active_model();
        let active_provider = self
            .state
            .choice
            .as_ref()
            .and_then(|choice| choice.provider.as_deref())
            .or_else(|| self.route.as_ref().map(|route| route.provider.as_str()));
        self.provider
            .models()
            .iter()
            .find(|m| m.id == model && active_provider.is_none_or(|p| m.provider == p))
            .and_then(|m| m.context_window)
            .filter(|w| *w > 0)
    }

    async fn maybe_auto_compact(&mut self, turn_id: &str) {
        if self.job.is_some() || self.auto_last_turn.as_deref() == Some(turn_id) {
            return;
        }
        if !self.provider.auto_compact() {
            return;
        }
        if self.provider.route().is_none() || self.provider.route() != self.route.as_ref() {
            return;
        }
        let active_provider = self.active_provider().map(str::to_owned);
        let model = self.active_model().to_owned();
        // Without a configured model window there is nothing reliable to
        // compare usage against, so automatic compaction does not guess.
        let Some(window) = self.context_window() else {
            return;
        };
        let (real_usage, same_model) = {
            let Some(turn) = self.state.turns.iter().find(|t| t.id == turn_id) else {
                return;
            };
            let used_provider = turn
                .choice
                .as_ref()
                .and_then(|c| c.provider.as_deref())
                .or_else(|| self.route.as_ref().map(|r| r.provider.as_str()));
            let used_model = turn.choice.as_ref().map_or_else(
                || self.route.as_ref().map(|r| r.model.as_str()),
                |c| Some(c.model.as_str()),
            );
            (
                turn.context_tokens,
                used_provider == active_provider.as_deref() && used_model == Some(model.as_str()),
            )
        };
        if !same_model {
            return;
        }
        // Reject low reported usage cheaply. If absent, let start_compaction
        // estimate and plan from the same branch snapshot.
        if real_usage.is_some() && !compaction::should_auto_compact(real_usage, Some(window)) {
            return;
        }
        self.auto_last_turn = Some(turn_id.to_owned());
        if let Err(error) = self.start_compaction(true).await {
            // Preparation failures leave history and any old summary untouched.
            let message = format!("{error:#}");
            if !message.contains("already") && !message.contains("another provider") {
                eprintln!(
                    "session {}: cannot start automatic compaction: {message}",
                    self.state.id
                );
            }
        }
    }

    async fn watch(&self, after: Option<u64>, interactive: bool) -> Result<Subscription> {
        // The mailbox cannot commit a new event between reading the cursor
        // and registering this receiver.
        let replay = match after {
            Some(cursor) => self.store.replay(&self.state.id, cursor).await?,
            None => None,
        };
        Ok(Subscription {
            providers: self.provider.names(),
            // Keep the picker usable even when the saved choice is historical.
            models: self.provider.models(),
            choice: self
                .provider
                .active_choice(self.route.as_ref(), self.state.choice.as_ref()),
            reset: self.reset.subscribe(),
            workspace: self.workspace.clone(),
            directory: self.directory.clone(),
            snapshot: replay.is_none().then(|| self.state.clone()),
            replay: replay.unwrap_or_default(),
            seq: self.state.seq,
            events: self.events.subscribe(),
            details: if interactive {
                self.details.visible(&self.state.turns)
            } else {
                vec![]
            },
            updates: self.updates.subscribe(),
            compaction: self.compaction.clone(),
            compaction_updates: self.compaction_tx.subscribe(),
            retry: self.retry.clone(),
            retry_updates: self.retry_tx.subscribe(),
            running_started_at_ms: self.state.running().and(self.running_started_at_ms),
        })
    }

    fn set_retry(&mut self, state: Option<crate::protocol::RetryState>) {
        if self.retry == state {
            return;
        }
        self.retry = state.clone();
        let _ = self.retry_tx.send(state);
    }

    async fn interrupt(&mut self, id: String, reason: &str) -> Result<()> {
        self.set_retry(None);
        self.running_started_at_ms = None;
        self.publish(Change::Finished {
            id,
            status: Status::Interrupted,
            stats: None,
            error: Some(reason.to_owned()),
        })
        .await
    }

    async fn run(mut self, mut rx: mpsc::Receiver<Command>) -> Result<()> {
        let mut active: Option<Stream> = None;
        let mut stop = None;
        loop {
            if active.is_none()
                && self.job.is_none()
                && let Some(index) = self
                    .state
                    .turns
                    .iter()
                    .position(|t| t.status == Status::Queued)
            {
                if self.compaction.phase != CompactionPhase::Idle {
                    self.set_compaction(CompactionState {
                        after_tokens: self.compaction.after_tokens,
                        estimated_for: self.compaction.estimated_for.clone(),
                        ..Default::default()
                    });
                }
                let id = self.state.turns[index].id.clone();
                let expected = self.store.turn_image_count(&self.state.id, &id).await?;
                let images = self.store.pending_images(&self.state.id, &id).await?;
                self.publish(Change::Started { id: id.clone() }).await?;
                self.running_started_at_ms = crate::store::feed::now_ms();
                if images.len() != expected {
                    self.interrupt(
                        id,
                        "Images for this message are no longer available. Send it again.",
                    )
                    .await?;
                    continue;
                }
                // Only send a request after its start is durable. A replacement
                // actor interrupts running work instead of reissuing the POST.
                // Main-model context comes from the active branch, not the UI page.
                let target = match self
                    .provider
                    .target(self.route.as_ref(), self.state.turns[index].choice.as_ref())
                {
                    Ok(target) => target,
                    Err(error) => {
                        self.interrupt(id, &error.to_string()).await?;
                        continue;
                    }
                };
                let model_context = self.store.model_context(&self.state.id, &id, false).await?;
                let executions = self
                    .store
                    .turn_executions(&self.state.id, &model_context.turns)
                    .await?;
                active = Some(
                    target.start(
                        self.workspace.clone(),
                        self.roster.clone().for_turn(&id),
                        crate::provider::History {
                            previous: &model_context.turns,
                            summary: model_context
                                .summary
                                .as_ref()
                                .map(|record| record.summary.as_str()),
                            details: &self.details,
                            executions: &executions,
                        },
                        TurnInput {
                            auto_compact: self.provider.auto_compact(),
                            shell: self.shells.get(&self.state.id),
                            turn: &self.state.turns[index],
                            images,
                        },
                    ),
                );
            }
            tokio::select! {
                (id, output) = Stream::next(&mut active) => {
                    let mut ack = None;
                    let mut auto_after = None;
                    let mut completed_execution = None;
                    let current=self.state.running().context("output for inactive turn")?;
                    let at=crate::protocol::Anchor{offset:current.output.len(),seq:self.state.seq};
                    let change = match output {
                        Output::TakeInput(reply)=>{
                            let result=self.take_input(active.as_mut().context("missing stream")?).await.map_err(|e|e.to_string());
                            let _=reply.send(result);continue;
                        }
                        Output::Detail(kind,text,preview)=>{
                            let detail=self.details.record(Detail{turn:id,kind,text,at,preview,started_ms:None,elapsed_ms:None},crate::store::feed::now_ms());
                            let archive = !matches!(detail.kind, crate::detail::Kind::Thinking)
                                && self.store.archive_dir().is_some()
                                && crate::store::archive::is_enabled();
                            if archive {
                                let _=self.updates.send(detail.clone());
                                if let Some(dir)=self.store.archive_dir() {
                                    crate::store::archive::record_detail(dir, &self.state.id, &detail).await;
                                }
                            } else {
                                let _=self.updates.send(detail);
                            }
                            continue;
                        }
                        Output::Retry(state) => {
                            self.set_retry(state);
                            continue;
                        }
                        Output::BeginRolling { before, cancel } => {
                            self.rolling_cancel = Some(cancel);
                            self.set_compaction(CompactionState {
                                phase: CompactionPhase::Preparing,
                                before_tokens: Some(before), automatic: true, ..Default::default()
                            });
                            continue;
                        }
                        Output::Compact(state) => {
                            if self.rolling_cancel.is_some() { self.set_compaction(state); }
                            continue;
                        }
                        Output::Checkpoint {summary,covered_steps,after_tokens,committed}=>{
                            if self.rolling_cancel.take().is_none() {
                                let _ = committed.send(Err("Compaction cancelled".into()));
                                continue;
                            }
                            self.set_compaction(CompactionState {
                                phase:CompactionPhase::Saving,
                                percent:compaction::PROGRESS_SAVING,
                                ..self.compaction.clone()
                            });
                            let marker = CompactionMarker {
                                id: crate::new_id(), turn: id.clone(), kind: CompactionKind::Rolling,
                                // The first execution record is the prompt, which is replayed verbatim.
                                covered_steps: Some(covered_steps.saturating_sub(1)), covered_turns: None,
                                before_tokens: self.compaction.before_tokens, after_tokens: Some(after_tokens),
                            };
                            let result = active.as_ref().context("missing active stream")?
                                .checkpoint(&self.store, &self.state.id, summary, covered_steps, &marker).await.map_err(|e|e.to_string());
                            let mut state = self.compaction.clone();
                            if let Err(message) = &result {
                                state.phase=CompactionPhase::Failed;
                                state.message=Some(message.clone());
                            } else {
                                self.record_marker(marker);
                                state.phase=CompactionPhase::Completed;
                                state.percent=compaction::PROGRESS_COMPLETE;
                                state.message=None;
                                state.after_tokens=Some(after_tokens);
                                state.estimated_for=Some(id.clone());
                            }
                            self.set_compaction(state);
                            let _=committed.send(result);
                            continue;
                        }
                        Output::Usage(context_tokens)=>{
                            let same_usage = current.context_tokens==context_tokens;
                            if context_tokens.is_some() && self.compaction.estimated_for.is_some() {
                                self.set_compaction(CompactionState::idle());
                            }
                            if same_usage{continue;}
                            Change::Usage{id:id.clone(),context_tokens}
                        }
                        Output::Text(text) => {
                            self.set_retry(None);
                            Change::Delta { id: id.clone(), text }
                        }
                        Output::Tool{mut step,committed}=>{
                            step.at=current.tools.iter().find(|s|s.index==step.index).map_or(at, |s|s.at);
                            ack=Some(committed);
                            self.set_retry(None);
                            Change::Tool{id:id.clone(),step}
                        }
                        Output::Finished(result) => {
                            let current_output = current.output.clone();
                            if self.job.is_none() && self.compaction.is_active() {
                                self.set_compaction(CompactionState{ phase:CompactionPhase::Failed, message:Some("Active turn ended before compaction finished".into()), ..self.compaction.clone() });
                            }
                            self.set_retry(None);
                            self.running_started_at_ms = None;
                            let stream = active.take();
                            let stats = stream.as_ref().map(Stream::stats);
                            let error = match result {
                                Ok(execution) => {
                                    completed_execution = Some(execution);
                                    None
                                }
                                Err(error) => {
                                    completed_execution =
                                        stream.map(|s| s.snapshot_execution(&current_output));
                                    Some(error)
                                }
                            };
                            let status = if error.is_some() { Status::Interrupted } else { Status::Completed };
                            // Never start an unmetered summary POST after a capped turn.
                            if status == Status::Completed && stats.as_ref().is_none_or(|s| s.max_requests.is_none()) { auto_after = Some(id.clone()); }
                            Change::Finished { id: id.clone(), status, error, stats }
                        }
                    };
                    if let Err(error) = self.publish_turn(change, Vec::new(), completed_execution).await {
                        // Never expose an uncommitted chunk or repeat the job.
                        // If even the interruption cannot be saved, stop this
                        // actor. Its next owner will recover from the database.
                        eprintln!("session {}: cannot save output: {error}",self.state.id);
                        self.interrupt(id, "Could not save the response").await?;
                        Stream::stop(&mut active).await;
                    } else if let Some(ack) = ack {
                        let _ = ack.send(());
                    } else if let Some(turn_id) = auto_after {
                        self.maybe_auto_compact(&turn_id).await;
                    }
                }
                (id, output) = next_compaction(&mut self.job) => {
                    self.handle_compaction_output(id, output).await?;
                }
                command = rx.recv() => match command {
                    Some(Command::Navigate(seq,target,reply))=>{let _=reply.send(self.navigate(seq,target).await);}
                    Some(Command::SetTools(seq,mode,reply))=>{let _=reply.send(self.set_tools(seq,mode).await);}
                    Some(Command::Select(choice,reply))=>{let _=reply.send(self.select(choice).await);}
                    Some(Command::Steer(id, agent, prompt, images, reply)) => {
                        let _ = reply.send(
                            self.steer(active.as_mut(), id, agent, prompt, images).await,
                        );
                    }
                    Some(Command::Submit(id, agent, prompt, images, max_requests, reply)) => {
                        let _ = reply.send(
                            self.submit(id, agent, prompt, images, max_requests).await,
                        );
                    }
                    Some(Command::Withdraw(id,operation,reply))=> {
                        let result=self.withdraw(id.clone(),operation).await;
                        if result.is_ok() && let Some(stream)=active.as_mut(){stream.forget(&id);}
                        let _=reply.send(result);
                    }
                    Some(Command::Cancel(id, reply)) => {
                        let result = self.cancel(id.clone(), &mut active).await;
                        if self.state.running().is_none() {
                            if self.job.is_none() && self.compaction.is_active() {
                                self.set_compaction(CompactionState { phase:CompactionPhase::Cancelled, ..self.compaction.clone() });
                            }
                            self.set_retry(None);
                            self.running_started_at_ms = None;
                        }
                        if result.is_ok() && let Some(stream)=active.as_mut(){stream.forget(&id);}
                        let _ = reply.send(result);
                        // On a failed cancellation commit the stopped request
                        // must be recovered from storage before running another.
                        ensure!(active.is_some() || self.state.running().is_none(), "could not persist cancellation");
                    }
                    Some(Command::Compact(reply)) => {
                        let result = self
                            .start_compaction(false)
                            .await
                            .map(|_| self.compaction.clone());
                        let _ = reply.send(result);
                    }
                    Some(Command::CancelCompaction(reply)) => {
                        let result = self.cancel_compaction().await;
                        let _ = reply.send(result);
                    }
                    Some(Command::RefreshModels(provider,reply)) => {
                        // Live streams own their original Remote. Only subsequent requests and
                        // new snapshots see the new catalog, never a different destination.
                        self.provider = provider
                            .for_route(self.route.as_ref())
                            .unwrap_or(provider);
                        self.reset.send_replace(());
                        let _ = reply.send(Ok(()));
                    }
                    Some(Command::Stats(id,reply)) => {
                        let stats = self.state.turns.iter().find(|turn| turn.id==id).and_then(|turn| {
                            if turn.status==Status::Running { active.as_ref().map(Stream::live_stats) }
                            else { turn.stats.clone() }
                        });
                        let _ = reply.send(Ok(stats));
                    }
                    Some(Command::TreeThoughts(reply)) => {
                        let rows = self.details.rows.iter().filter(|row| row.kind == crate::detail::Kind::Thinking).cloned().collect();
                        let _ = reply.send(Ok(rows));
                    }
                    Some(Command::Watch(after,interactive,reply)) => { let _ = reply.send(self.watch(after,interactive).await); }
                    Some(Command::Shutdown(reply)) => { stop = Some(reply); break; }
                    None => break,
                }
            }
        }
        if let Some(job) = self.job.take() {
            let percent = self.compaction.percent;
            let automatic = job.automatic;
            job.stream.stop().await;
            self.set_compaction(CompactionState {
                started_at_ms: None,
                phase: CompactionPhase::Cancelled,
                percent,
                automatic,
                message: None,
                ..Default::default()
            });
            self.refresh_busy();
        }
        Stream::stop(&mut active).await;
        drop(rx);
        if let Some(reply) = stop {
            let _ = reply.send(());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Change, Status};
    use crate::support::{Loopback, Reply};
    use std::time::Duration;

    async fn setup<const N: usize>(
        id: &str,
        script: [Reply; N],
    ) -> (tempfile::TempDir, Store, Session, Loopback) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("sessions.sqlite3"))
            .await
            .unwrap();
        let model = Loopback::start(script);
        model.configure(dir.path());
        let provider = Provider::load(dir.path(), false).unwrap();
        store
            .create(id, "test", provider.route(), None, None)
            .await
            .unwrap();
        let session = Session::start(store.clone(), id.to_owned(), provider, Default::default())
            .await
            .unwrap();
        (dir, store, session, model)
    }

    #[tokio::test]
    async fn tool_mode_changes_require_a_current_session_and_the_original_directory() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?.join("project");
        std::fs::create_dir(&root)?;
        let store = Store::open(dir.path().join("sessions.sqlite3")).await?;
        let model = Loopback::start([]);
        model.configure(dir.path());
        let provider = Provider::load(dir.path(), false)?;
        store
            .create("s", "test", provider.route(), None, Some(root.clone()))
            .await?;
        let session =
            Session::start(store.clone(), "s".into(), provider, Default::default()).await?;
        let mut sub = session.subscribe(None, false).await?;
        assert_eq!(sub.directory, Some(root.clone()));
        let ws = session.set_tools(sub.seq, ToolMode::Edit).await?;
        assert_eq!(ws.root, root);
        let event = sub.events.try_recv()?;
        assert_eq!(
            event.change,
            Change::ToolsChanged {
                workspace: ws.clone()
            }
        );
        assert_eq!(store.binding("s").await?.1, Some(ws.clone()));
        assert!(session.set_tools(sub.seq, ToolMode::Full).await.is_err());
        assert_eq!(session.set_tools(event.seq, ToolMode::Edit).await?, ws);
        std::fs::rename(&root, dir.path().join("previous"))?;
        std::fs::create_dir(&root)?;
        let err = session
            .set_tools(event.seq, ToolMode::Full)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("replaced"));
        let ready = session.subscribe(None, false).await?;
        assert_eq!(ready.workspace, Some(ws));
        assert!(ready.directory.is_none());
        assert_eq!(ready.seq, event.seq);
        assert!(sub.events.is_empty());
        assert_eq!(model.request_count(), 0);
        session.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn streams_model_reply_persisted_before_broadcast() {
        let (_dir, store, session, model) = setup("s1", [Reply::Complete("你好，终端")]).await;
        let mut sub = session.subscribe(None, false).await.unwrap();
        assert!(sub.snapshot.is_some());
        assert!(sub.replay.is_empty());
        assert_eq!(sub.seq, 0);

        let turn = session
            .submit("a".into(), "你好，世界".into())
            .await
            .unwrap();
        assert_eq!(turn.prompt, "你好，世界");
        assert_eq!(turn.status, Status::Queued);

        let mut output = String::new();
        let mut last_seq = 0;
        let deadline = Duration::from_secs(5);
        let finished = tokio::time::timeout(deadline, async {
            loop {
                let event = sub.events.recv().await.unwrap();
                assert_eq!(event.seq, last_seq + 1);
                last_seq = event.seq;
                match event.change {
                    Change::ToolsChanged { .. }
                    | Change::Selected { .. }
                    | Change::Guided { .. }
                    | Change::Withdrawn { .. } => {
                        unreachable!()
                    }
                    Change::Queued { .. } => {}
                    Change::Usage { .. } | Change::Tool { .. } => unreachable!(),
                    Change::Started { id } => assert_eq!(id, "a"),
                    Change::Delta { id, text } => {
                        assert_eq!(id, "a");
                        output.push_str(&text);
                    }
                    Change::Finished {
                        id, status, error, ..
                    } => {
                        assert!(error.is_none());
                        assert_eq!(id, "a");
                        assert_eq!(status, Status::Completed);
                        break;
                    }
                }
            }
        })
        .await;
        assert!(finished.is_ok(), "stream did not finish in time");
        assert_eq!(output, "你好，终端");
        assert_eq!(model.request_count(), 1);

        let saved = store.turn("s1", "a").await.unwrap().unwrap();
        assert_eq!(saved.status, Status::Completed);
        assert_eq!(saved.output, output);
        session.shutdown().await;
    }

    #[tokio::test]
    async fn submit_is_idempotent_and_queue_is_bounded() {
        let (_dir, _store, session, _model) = setup("s2", []).await;
        let first = session.submit("t0".into(), "one".into()).await.unwrap();
        let again = session.submit("t0".into(), "one".into()).await.unwrap();
        assert_eq!(first.id, again.id);
        assert_eq!(again.prompt, "one");
        assert!(
            session
                .submit("t0".into(), "different".into())
                .await
                .is_err()
        );

        for i in 1..=MAX_QUEUED {
            session
                .submit(format!("t{i}"), format!("p{i}"))
                .await
                .unwrap();
        }
        assert!(session.submit("overflow".into(), "x".into()).await.is_err());
        let cancelled = session.cancel("t1".into()).await.unwrap();
        assert_eq!(cancelled.status, Status::Cancelled);
        let other = session.cancel("t2".into()).await.unwrap();
        assert_eq!(other.status, Status::Cancelled);
        session.submit("after".into(), "y".into()).await.unwrap();
        session.shutdown().await;
    }

    #[tokio::test]
    async fn cancel_only_affects_named_turn() {
        let (_dir, store, session, _model) = setup("s3", []).await;
        session.submit("a".into(), "first".into()).await.unwrap();
        let cancelled = session.cancel("a".into()).await.unwrap();
        assert_eq!(cancelled.status, Status::Cancelled);
        assert!(session.cancel("missing".into()).await.is_err());

        let next = session.submit("b".into(), "second".into()).await.unwrap();
        assert_eq!(next.id, "b");
        // A repeated cancel for the old turn must not touch the new one.
        let stale = session.cancel("a".into()).await.unwrap();
        assert_eq!(stale.status, Status::Cancelled);
        let current = store.turn("s3", "b").await.unwrap().unwrap();
        assert!(!current.status.is_finished());
        session.shutdown().await;
    }

    #[tokio::test]
    async fn image_turns_clear_pending_and_reject_oversize() {
        let (_dir, store, session, model) = setup(
            "img",
            [
                Reply::Complete("image received"),
                Reply::Complete("text received"),
            ],
        )
        .await;
        let image = ImageData::from_bytes(&crate::raster::test_png()).unwrap();
        let mut sub = session.subscribe(None, false).await.unwrap();
        let turn = session
            .submit_images("a".into(), None, "look".into(), vec![image], None)
            .await
            .unwrap();
        assert_eq!(turn.prompt, "[Image #1] look");
        assert_eq!(turn.status, Status::Queued);
        let finished = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = sub.events.recv().await.unwrap();
                if matches!(
                    &event.change,
                    Change::Finished {
                        id,
                        status: Status::Completed,
                        ..
                    } if id == "a"
                ) {
                    break;
                }
            }
        })
        .await;
        assert!(finished.is_ok());
        assert!(store.pending_images("img", "a").await.unwrap().is_empty());
        assert_eq!(store.turn_image_count("img", "a").await.unwrap(), 0);
        assert_eq!(
            store.turn("img", "a").await.unwrap().unwrap().output,
            "image received"
        );

        // Literal placeholder-looking text must still run without an image payload.
        let mut sub = session.subscribe(None, false).await.unwrap();
        let lit = session
            .submit("lit".into(), "[Image #1] literal".into())
            .await
            .unwrap();
        assert_eq!(lit.prompt, "[Image #1] literal");
        let finished = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = sub.events.recv().await.unwrap();
                if matches!(
                    &event.change,
                    Change::Finished {
                        id,
                        status: Status::Completed,
                        ..
                    } if id == "lit"
                ) {
                    break;
                }
            }
        })
        .await;
        assert!(finished.is_ok());
        assert_eq!(
            store.turn("img", "lit").await.unwrap().unwrap().output,
            "text received"
        );
        assert_eq!(model.request_count(), 2);

        let mut big = ImageData::from_bytes(&crate::raster::test_png()).unwrap();
        big.data = "A".repeat(crate::raster::MAX_ENCODED_BYTES + 4);
        let err = session
            .submit_images("big".into(), None, "x".into(), vec![big], None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("5 MiB"));
        assert!(store.turn("img", "big").await.unwrap().is_none());
        session.shutdown().await;
    }

    #[tokio::test]
    async fn unconfigured_session_rejects_new_work_and_interrupts_a_saved_queue() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("sessions.sqlite3")).await?;
        store.create("old", "test", None, None, None).await?;
        store
            .append(
                "old",
                &Event {
                    seq: 1,
                    change: Change::Queued {
                        id: "queued".into(),
                        agent: None,
                        max_requests: None,
                        prompt: "old prompt".into(),
                        steering: false,
                    },
                },
            )
            .await?;
        let session = Session::start(
            store.clone(),
            "old".into(),
            Provider::default(),
            Default::default(),
        )
        .await?;
        let mut sub = session.subscribe(None, false).await?;
        let mut snapshot = sub.snapshot.take().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !snapshot.turns[0].status.is_finished() {
                snapshot.apply(&sub.events.recv().await.unwrap()).unwrap();
            }
        })
        .await?;
        let saved = store.turn("old", "queued").await?.unwrap();
        assert_eq!(saved.status, Status::Interrupted);
        assert_eq!(saved.prompt, "old prompt");
        assert!(saved.output.is_empty());
        assert_eq!(
            saved.error.as_deref(),
            Some(crate::provider::CONFIGURE_MODEL)
        );
        assert!(!session.is_busy());
        let image = ImageData::from_bytes(&crate::raster::test_png())?;
        let error = session
            .submit_images("photo".into(), None, "".into(), vec![image], None)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), crate::provider::CONFIGURE_MODEL);
        assert!(store.turn("old", "photo").await?.is_none());
        assert!(store.pending_images("old", "photo").await?.is_empty());
        assert!(session.compact().await.is_err());
        assert_eq!(store.load("old").await?, snapshot);
        session.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn queued_image_turn_without_payload_is_interrupted_clearly() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sessions.sqlite3");
        let store = Store::open(path.clone()).await?;
        store.create("s", "test", None, None, None).await?;
        let image = ImageData::from_bytes(&crate::raster::test_png())?;
        let (mime, bytes) = image.decode()?;
        store
            .append_images(
                "s",
                &Event {
                    seq: 1,
                    change: Change::Queued {
                        id: "img".into(),
                        agent: None,
                        max_requests: None,
                        prompt: "[Image #1] hi".into(),
                        steering: false,
                    },
                },
                vec![(mime, bytes)],
            )
            .await?;
        let conn = rusqlite::Connection::open(&path)?;
        conn.execute(
            "DELETE FROM pending_images WHERE session='s' AND turn='img'",
            [],
        )?;
        drop(conn);
        let session = Session::start(
            store.clone(),
            "s".into(),
            Provider::default(),
            Default::default(),
        )
        .await?;
        let mut sub = session.subscribe(None, false).await?;
        let mut state = sub.snapshot.take().unwrap();
        let deadline = Duration::from_secs(5);
        while !state
            .turns
            .iter()
            .any(|turn| turn.id == "img" && turn.status.is_finished())
        {
            let event = tokio::time::timeout(deadline, sub.events.recv())
                .await?
                .unwrap();
            state.apply(&event)?;
        }
        let turn = state.turns.iter().find(|turn| turn.id == "img").unwrap();
        assert_eq!(turn.status, Status::Interrupted);
        assert!(
            turn.error
                .as_deref()
                .unwrap_or("")
                .contains("Images for this message are no longer available")
        );
        assert_eq!(turn.prompt, "[Image #1] hi");
        assert!(store.pending_images("s", "img").await?.is_empty());
        assert_eq!(store.turn_image_count("s", "img").await?, 0);
        session.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn subscribe_replays_or_falls_back_to_snapshot() {
        let (_dir, _store, session, _model) = setup("s4", []).await;
        let full = session.subscribe(None, false).await.unwrap();
        assert_eq!(full.snapshot.unwrap().id, "s4");
        assert!(full.replay.is_empty());

        let replayed = session.subscribe(Some(0), false).await.unwrap();
        assert!(replayed.snapshot.is_none());
        assert!(replayed.replay.is_empty());
        assert_eq!(replayed.seq, 0);

        let stale = session.subscribe(Some(99), false).await.unwrap();
        assert!(stale.snapshot.is_some());
        assert!(stale.replay.is_empty());
        session.shutdown().await;
    }

    #[tokio::test]
    async fn stalled_reader_does_not_block_publication_and_recovers_from_disk() {
        let (_dir, store, session, _model) = setup("slow", []).await;
        let mut stalled = session.subscribe(None, false).await.unwrap();
        let mut live = session.subscribe(None, false).await.unwrap();
        let mut view = live.snapshot.take().unwrap();
        for n in 0..=LIVE_BUFFER {
            let id = format!("t{n}");
            session.submit(id.clone(), "round".into()).await.unwrap();
            session.cancel(id.clone()).await.unwrap();
            loop {
                let event = tokio::time::timeout(Duration::from_secs(2), live.events.recv())
                    .await
                    .unwrap()
                    .unwrap();
                view.apply(&event).unwrap();
                if matches!(event.change, Change::Finished { .. }) {
                    break;
                }
            }
        }
        assert!(matches!(
            stalled.events.recv().await,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
        assert_eq!(
            view,
            session
                .subscribe(None, false)
                .await
                .unwrap()
                .snapshot
                .unwrap()
        );
        assert_eq!(view, store.load("slow").await.unwrap());
        assert_eq!(view.turns.len(), MAX_TURNS);
        let first = session.submit("t0".into(), "round".into()).await.unwrap();
        assert_eq!(first.status, Status::Cancelled);
        assert_eq!(
            view.seq,
            session.subscribe(Some(view.seq), false).await.unwrap().seq
        );
        session.shutdown().await;
    }

    fn test_image(pixel: [u8; 4]) -> ImageData {
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(2, 1, image::Rgba(pixel)))
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        ImageData::from_bytes(&bytes).unwrap()
    }

    #[tokio::test]
    async fn duplicate_image_requests_are_checked_across_statuses() {
        let (_dir, store, session, _model) = setup("dup", []).await;
        let a = test_image([3, 14, 107, 128]);
        let b = test_image([4, 15, 108, 129]);
        let mut sub = session.subscribe(None, false).await.unwrap();
        let run = session
            .submit_images("run".into(), None, "look".into(), vec![a.clone()], None)
            .await
            .unwrap();
        assert_eq!(run.status, Status::Queued);
        let started = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = sub.events.recv().await.unwrap();
                if matches!(&event.change, Change::Started { id } if id == "run") {
                    break;
                }
            }
        })
        .await;
        assert!(started.is_ok());
        assert!(store.pending_images("dup", "run").await.unwrap().is_empty());
        assert_eq!(
            session
                .submit_images("run".into(), None, "look".into(), vec![a.clone()], None)
                .await
                .unwrap()
                .status,
            Status::Running
        );
        assert!(
            session
                .submit_images("run".into(), None, "look".into(), vec![b.clone()], None)
                .await
                .is_err()
        );
        assert!(
            session
                .submit_images(
                    "run".into(),
                    None,
                    "[Image #1] look".into(),
                    Vec::new(),
                    None
                )
                .await
                .is_err()
        );

        let queued = session
            .submit_images(
                "q".into(),
                None,
                "q".into(),
                vec![a.clone(), b.clone()],
                None,
            )
            .await
            .unwrap();
        assert_eq!(queued.status, Status::Queued);
        assert_eq!(
            session
                .submit_images(
                    "q".into(),
                    None,
                    "q".into(),
                    vec![a.clone(), b.clone()],
                    None
                )
                .await
                .unwrap()
                .status,
            Status::Queued
        );
        assert!(
            session
                .submit_images(
                    "q".into(),
                    None,
                    "q".into(),
                    vec![b.clone(), a.clone()],
                    None
                )
                .await
                .is_err()
        );
        assert!(
            session
                .submit_images("q".into(), None, "q".into(), vec![a.clone()], None)
                .await
                .is_err()
        );
        assert_eq!(
            session.cancel("q".into()).await.unwrap().status,
            Status::Cancelled
        );
        assert_eq!(
            session
                .submit_images(
                    "q".into(),
                    None,
                    "q".into(),
                    vec![a.clone(), b.clone()],
                    None
                )
                .await
                .unwrap()
                .status,
            Status::Cancelled
        );
        assert!(
            session
                .submit_images(
                    "q".into(),
                    None,
                    "q".into(),
                    vec![b.clone(), a.clone()],
                    None
                )
                .await
                .is_err()
        );
        session.shutdown().await;
    }

    #[tokio::test]
    async fn duplicate_image_requests_survive_restart_and_reject_old_records() {
        let (dir, store, session, _model) = setup("restart", [Reply::Complete("done")]).await;
        let a = test_image([3, 14, 107, 128]);
        let b = test_image([4, 15, 108, 129]);
        let mut sub = session.subscribe(None, false).await.unwrap();
        let queued = session
            .submit_images("done".into(), None, "look".into(), vec![a.clone()], None)
            .await
            .unwrap();
        assert_eq!(queued.status, Status::Queued);
        let finished = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = sub.events.recv().await.unwrap();
                if matches!(
                    &event.change,
                    Change::Finished {
                        id,
                        status: Status::Completed,
                        ..
                    } if id == "done"
                ) {
                    break;
                }
            }
        })
        .await;
        assert!(finished.is_ok());
        assert!(
            store
                .pending_images("restart", "done")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.turn_image_count("restart", "done").await.unwrap(), 0);
        assert_eq!(
            session
                .submit_images("done".into(), None, "look".into(), vec![a.clone()], None)
                .await
                .unwrap()
                .status,
            Status::Completed
        );
        assert!(
            session
                .submit_images("done".into(), None, "look".into(), vec![b.clone()], None)
                .await
                .is_err()
        );
        assert!(
            session
                .submit_images(
                    "done".into(),
                    None,
                    "[Image #1] look".into(),
                    Vec::new(),
                    None
                )
                .await
                .is_err()
        );
        session.shutdown().await;
        drop(session);
        drop(store);

        let path = dir.path().join("sessions.sqlite3");
        let store = Store::open(path.clone()).await.unwrap();
        let provider = Provider::load(dir.path(), false).unwrap();
        let session = Session::start(
            store.clone(),
            "restart".into(),
            provider,
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            session
                .submit_images("done".into(), None, "look".into(), vec![a.clone()], None)
                .await
                .unwrap()
                .status,
            Status::Completed
        );
        assert!(
            session
                .submit_images("done".into(), None, "look".into(), vec![b.clone()], None)
                .await
                .is_err()
        );
        session.shutdown().await;
        drop(session);
        drop(store);

        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "DELETE FROM turn_image_digests WHERE session='restart' AND turn='done'",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turn_images(session,turn,count) VALUES ('restart','done',1)",
                [],
            )
            .unwrap();
        }
        let store = Store::open(path.clone()).await.unwrap();
        let provider = Provider::load(dir.path(), false).unwrap();
        let session = Session::start(store, "restart".into(), provider, Default::default())
            .await
            .unwrap();
        assert!(
            session
                .submit_images("done".into(), None, "look".into(), vec![a.clone()], None)
                .await
                .is_err()
        );
        assert!(
            session
                .submit_images(
                    "done".into(),
                    None,
                    "[Image #1] look".into(),
                    Vec::new(),
                    None
                )
                .await
                .is_err()
        );
        session.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_finishes_pending_writes_and_rejects_new_work() {
        let (_dir, store, session, _model) = setup("s5", []).await;
        session.submit("a".into(), "keep me".into()).await.unwrap();
        assert!(session.is_busy());
        session.shutdown().await;
        assert!(!session.is_busy());
        let saved = store.turn("s5", "a").await.unwrap().unwrap();
        assert_eq!(saved.prompt, "keep me");
        assert!(session.submit("b".into(), "late".into()).await.is_err());
    }
}
