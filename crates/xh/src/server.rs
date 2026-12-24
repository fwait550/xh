//! Exactly one service owns a profile. Only dispatch holds the registry lock,
//! never a slow socket write or the execution of a turn.
use crate::{
    protocol::{AgentOp, Reply, Request, ToolMode},
    provider::Provider,
    session::{Session, Subscription},
    store::{Store, roster::Roster},
    tools::shell::{Environment, Shells},
    transport::{LocalStream, Profile, read_request, send_reply},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    fs::{self, File},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, BufReader},
    sync::{Mutex, broadcast, watch},
    task::JoinSet,
    time::{Instant, interval, timeout},
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

const IDLE: Duration = Duration::from_secs(60);
const MAX_CLIENTS: usize = 128;

// Only one service may hold the profile lock at a time.
struct Owner {
    _lock: File,
}

impl Owner {
    fn acquire(profile: &Profile) -> Result<Option<Self>> {
        profile.prepare(true)?;
        let mut options = File::options();
        #[cfg(unix)]
        options.mode(0o600);
        let lock = options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(profile.dir.join("server.lock"))?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        Ok(Some(Self { _lock: lock }))
    }
}

struct Live {
    session: Session,
    connected: watch::Sender<usize>,
}

impl Live {
    fn count(&self) -> usize {
        *self.connected.borrow()
    }
}

struct Viewer {
    list_changes: watch::Sender<()>,
    interactive: bool,
    id: String,
    session: Session,
    count: watch::Sender<usize>,
    updates: watch::Receiver<usize>,
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.count.send_modify(|count| *count -= 1);
        self.list_changes.send_replace(());
    }
}

struct Hub {
    profile_dir: PathBuf,
    provider: Provider,
    store: Store,
    live: HashMap<String, Live>,
    // Shell bindings outlive idle actors, but never the service process.
    shells: Shells,
    closing: watch::Sender<bool>,
    last_active: Instant,
    web: crate::web::Gateway,
}

impl Hub {
    async fn open(
        profile: &Profile,
        closing: watch::Sender<bool>,
        provider: Provider,
    ) -> Result<Self> {
        let store = Store::open(profile.dir.join("sessions.sqlite3")).await?;
        let shell_path = crate::provider::shell_path(&profile.dir)?;
        let mut hub = Self {
            profile_dir: profile.dir.clone(),
            provider,
            store,
            live: HashMap::new(),
            shells: Shells::new(shell_path),
            closing,
            last_active: Instant::now(),
            web: crate::web::Gateway::new(profile.clone()),
        };
        for id in hub.store.unfinished().await? {
            hub.session(&id).await?;
        }
        Ok(hub)
    }

    async fn session(&mut self, id: &str) -> Result<&Live> {
        if self
            .live
            .get(id)
            .is_none_or(|live| live.session.is_closed())
        {
            let session = Session::start(
                self.store.clone(),
                id.to_owned(),
                self.provider.clone(),
                self.shells.clone(),
            )
            .await?;
            // Old viewers may still be draining their subscriptions. Keep the
            // same counter until the last viewer of either actor drops.
            if let Some(live) = self.live.get_mut(id) {
                live.session = session;
            } else {
                self.live.insert(
                    id.to_owned(),
                    Live {
                        session,
                        connected: watch::channel(0).0,
                    },
                );
            }
        }
        Ok(&self.live[id])
    }

    fn connected(&self) -> usize {
        self.live.values().map(Live::count).sum()
    }

    fn busy(&self) -> usize {
        self.live.values().filter(|s| s.session.is_busy()).count()
    }

    fn check_subscriber_capacity(&self) -> Result<()> {
        // Leave capacity for cancellation, status and other commands.
        ensure!(
            self.connected() + self.store.list_changes.receiver_count() < MAX_CLIENTS - 1,
            "too many subscribers"
        );
        Ok(())
    }

    // Inspect ongoing work on demand without generating a durable event per request.
    async fn with_live_stats(
        &self,
        session: &str,
        turns: &mut [crate::protocol::Turn],
    ) -> Result<()> {
        if let Some(live) = self.live.get(session)
            && let Some(turn) = turns
                .iter_mut()
                .find(|turn| turn.status == crate::protocol::Status::Running)
            && !live.session.is_closed()
        {
            turn.stats = live.session.live_stats(turn.id.clone()).await?;
        }
        Ok(())
    }

    async fn sessions(&self, preview: bool) -> Result<Reply> {
        let mut sessions = self.store.list(preview).await?;
        for summary in &mut sessions {
            summary.connected = self.live.get(&summary.id).map_or(0, Live::count);
        }
        Ok(Reply::Sessions { sessions })
    }

    // Only a full-mode creator, the client enabling full mode, or the first
    // sender after restart supplies an environment. A viewer never replaces it.
    async fn environment_root(&self, req: &Request) -> Result<Option<PathBuf>> {
        let Some(session) = req.shell_session() else {
            return Ok(None);
        };
        if self.shells.get(session).is_some() {
            return Ok(None);
        }
        if let Request::Start(init) | Request::Create(init) | Request::Import { init, .. } = req {
            return Ok(init.workspace.as_ref().map(|ws| ws.root.clone()));
        }
        let (_, workspace, directory) = self.store.binding(session).await?;
        if matches!(req, Request::SetTools { .. }) {
            return Ok(workspace.map(|ws| ws.root).or(directory));
        }
        Ok(workspace
            .filter(|ws| ws.mode == ToolMode::Full)
            .map(|ws| ws.root))
    }

    async fn dispatch(
        &mut self,
        req: Request,
        env: Option<(PathBuf, Environment)>,
    ) -> Result<Response> {
        ensure!(!*self.closing.borrow(), "server is shutting down");
        self.last_active = Instant::now();
        Ok(Response::Single(match req {
            Request::Tree { session } => {
                let (seq, nodes, active) = match self.live.get(&session) {
                    Some(live) if !live.session.is_closed() => {
                        let mut thoughts = self.store.tree_thoughts(&session).await?;
                        let live_thoughts = live.session.tree_thoughts().await?;
                        if !live_thoughts.is_empty() {
                            let saved: std::collections::HashSet<String> =
                                thoughts.iter().map(|row| row.turn.clone()).collect();
                            thoughts.extend(
                                live_thoughts
                                    .into_iter()
                                    .filter(|row| !saved.contains(&row.turn)),
                            );
                        }
                        self.store.tree_with_thoughts(session, thoughts).await?
                    }
                    _ => self.store.tree(session).await?,
                };
                Reply::Tree { seq, nodes, active }
            }
            Request::Navigate {
                session,
                seq,
                target,
            } => {
                let draft = self
                    .session(&session)
                    .await?
                    .session
                    .navigate(seq, target)
                    .await?;
                Reply::Navigated { draft }
            }
            Request::Observe { session, name } => {
                let roster = self.session(&session).await?.session.roster.clone();
                return Ok(Response::Observe(roster, name));
            }
            Request::Agents { session, action } => {
                agent_reply(&self.session(&session).await?.session.roster, &action).await?
            }
            Request::RefreshModels => {
                let previous = self.provider.clone();
                let dir = self.profile_dir.clone();
                let provider =
                    tokio::task::spawn_blocking(move || previous.refresh_models(&dir)).await??;
                self.provider = provider.clone();
                for live in self.live.values() {
                    if !live.session.is_closed() {
                        live.session.refresh_models(provider.clone()).await?;
                    }
                }
                Reply::ModelsRefreshed
            }
            Request::Web { action, id } => Reply::Web {
                data: self.web.manage(&action, id.as_deref()).await?,
            },
            Request::Status => Reply::Server {
                protocol: Some(crate::protocol::SERVICE_PROTOCOL),
                model: self.provider.route().map(|r| r.model.clone()),
                running: true,
                pid: Some(std::process::id()),
                connected: self.connected(),
                busy: self.busy(),
            },
            Request::Stop => {
                ensure!(
                    self.busy() == 0,
                    "tasks are still running or queued. Cancel them or wait for completion"
                );
                self.closing.send_replace(true);
                return Ok(Response::Stop);
            }
            Request::Start(mut init) => {
                self.check_subscriber_capacity()?;
                let provider = self.provider.for_route(init.route.as_ref())?;
                if let Some(choice) = &mut init.choice {
                    *choice = provider.resolve_choice(choice)?;
                }
                let session = init.session.clone();
                self.store.start(init).await?;
                self.shells.bind(&session, env);
                let result = self.watch(session.clone(), None, true).await;
                if result.is_err() {
                    self.shells.remove(&session);
                    self.store.discard_draft(session).await?;
                }
                return result;
            }
            Request::Draft { session, text } => Reply::Drafts {
                data: crate::web::drafts::terminal(&self.profile_dir, session, text).await?,
            },
            Request::Export { session } => {
                ensure!(
                    !self.live.get(&session).is_some_and(|s| s.session.is_busy()),
                    "wait for this session to finish before exporting"
                );
                Reply::Exported {
                    data: self.store.export_session(&session).await?,
                }
            }
            Request::Import { init, data } => {
                self.provider.check(init.route.as_ref())?;
                let session = init.session.clone();
                self.store.import_session(data, init).await?;
                self.shells.bind(&session, env);
                Reply::Created { session }
            }
            Request::Create(init) => {
                self.provider.check(init.route.as_ref())?;
                let session = init.session.clone();
                self.store.reserve(init).await?;
                self.shells.bind(&session, env);
                Reply::Created { session }
            }
            Request::List => self.sessions(false).await?,
            Request::Browse => {
                self.check_subscriber_capacity()?;
                return Ok(Response::Browse(self.store.list_changes.subscribe()));
            }
            Request::Delete { session, seq } => {
                // The hub serializes admission, attachment and removal. Recheck
                // the durable sequence even if the row looked idle in the UI.
                if let Some(live) = self.live.get(&session) {
                    ensure!(live.count() == 0, "Session has connected clients");
                    ensure!(
                        !live.session.is_busy(),
                        "Session has running or queued work"
                    );
                }
                self.store.delete(session.clone(), seq).await?;
                self.shells.remove(&session);
                if let Some(live) = self.live.remove(&session) {
                    live.session.shutdown().await;
                }
                self.store.list_changes.send_replace(());
                Reply::Deleted { session }
            }
            Request::History { session, before } => {
                let mut turns = self.store.history(&session, before.as_deref()).await?;
                self.with_live_stats(&session, &mut turns).await?;
                Reply::History { session, turns }
            }
            Request::Details {
                session,
                agent,
                turns,
                focus,
            } => {
                let rows = self
                    .store
                    .history_details(&session, agent.as_deref(), &turns, focus.as_ref())
                    .await?;
                Reply::Details {
                    session,
                    reset: false,
                    rows,
                }
            }
            Request::Get { session, id } => {
                let mut turn = self
                    .store
                    .turn(&session, &id)
                    .await?
                    .context("unknown turn")?;
                self.with_live_stats(&session, std::slice::from_mut(&mut turn))
                    .await?;
                Reply::Turn { session, turn }
            }
            Request::SetTools {
                session,
                route,
                seq,
                mode,
            } => {
                self.provider.check(Some(&route))?;
                let workspace = self
                    .session(&session)
                    .await?
                    .session
                    .set_tools(seq, mode)
                    .await?;
                self.shells.bind(&session, env);
                Reply::ToolsSet { workspace }
            }
            Request::Select {
                session,
                route,
                choice,
            } => {
                self.provider.check(Some(&route))?;
                let choice = self.session(&session).await?.session.select(choice).await?;
                Reply::Selected { choice }
            }
            Request::Steer {
                session,
                id,
                prompt,
                images,
                route,
            } => {
                self.provider.check(route.as_ref())?;
                let target = self.session(&session).await?.session.clone();
                self.shells.bind(&session, env);
                target.steer(id.clone(), prompt, images).await?;
                Reply::Accepted { id }
            }
            Request::Submit {
                session,
                id,
                prompt,
                images,
                max_requests,
                route,
            } => {
                self.provider.check(route.as_ref())?;
                let target = self.session(&session).await?.session.clone();
                self.shells.bind(&session, env);
                let turn = target
                    .submit_images(id, prompt, images, max_requests)
                    .await?;
                Reply::Turn { session, turn }
            }
            Request::Withdraw {
                session,
                id,
                operation,
            } => {
                let images = self
                    .session(&session)
                    .await?
                    .session
                    .withdraw(id.clone(), operation)
                    .await?;
                Reply::Withdrawn { id, images }
            }
            Request::Cancel { session, id } => {
                let turn = self.session(&session).await?.session.cancel(id).await?;
                Reply::Turn { session, turn }
            }
            Request::Compact { session } => {
                let state = self.session(&session).await?.session.compact().await?;
                Reply::Compaction { session, state }
            }
            Request::CancelCompaction { session } => {
                let state = self
                    .session(&session)
                    .await?
                    .session
                    .cancel_compaction()
                    .await?;
                Reply::Compaction { session, state }
            }
            Request::Watch {
                session,
                after,
                interactive,
            } => {
                self.check_subscriber_capacity()?;
                return self.watch(session, after, interactive).await;
            }
        }))
    }

    async fn watch(
        &mut self,
        session: String,
        after: Option<u64>,
        interactive: bool,
    ) -> Result<Response> {
        let list_changes = self.store.list_changes.clone();
        let live = self.session(&session).await?;
        let sub = live.session.subscribe(after, interactive).await?;
        live.connected.send_modify(|n| *n += 1);
        list_changes.send_replace(());
        let viewer = Viewer {
            list_changes,
            interactive,
            id: session,
            session: live.session.clone(),
            count: live.connected.clone(),
            updates: live.connected.subscribe(),
        };
        Ok(Response::Watch(viewer, Box::new(sub)))
    }

    // Admission and cleanup both hold the registry lock. A simultaneous first
    // submit either saves the draft before this check, or fails without running.
    async fn release(&mut self, id: String, sweep: bool) {
        if !self
            .live
            .get(&id)
            .is_some_and(|s| s.count() == 0 && !s.session.is_busy())
        {
            return;
        }
        let discarded = match self.store.discard_draft(id.clone()).await {
            Ok(discarded) => discarded,
            Err(error) => {
                eprintln!("cannot discard empty session: {error}");
                return;
            }
        };
        if discarded {
            self.shells.remove(&id);
        }
        if (sweep || discarded)
            && let Some(live) = self.live.remove(&id)
        {
            live.session.shutdown().await;
        }
    }

    async fn maintain(&mut self, auto_stop: bool) -> bool {
        // A failed worker may have no viewers left to reconnect it. Reopen
        // from committed state, retaining the busy flag if recovery fails.
        for (id, live) in &mut self.live {
            if live.session.is_closed() && live.session.is_busy() {
                match Session::start(
                    self.store.clone(),
                    id.clone(),
                    self.provider.clone(),
                    self.shells.clone(),
                )
                .await
                {
                    Ok(session) => live.session = session,
                    Err(error) => eprintln!("cannot recover session {id}: {error}"),
                }
            }
        }
        if self.store.list_changes.receiver_count() > 0
            || self
                .live
                .values()
                .any(|s| s.count() != 0 || s.session.is_busy())
        {
            self.last_active = Instant::now();
        }
        let idle = self
            .live
            .iter()
            .filter(|(_, s)| s.count() == 0 && !s.session.is_busy())
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in idle {
            self.release(id, true).await;
        }
        auto_stop && !self.web.pinned() && self.last_active.elapsed() >= IDLE
    }
}

enum Response {
    Stop,
    Browse(watch::Receiver<()>),
    Single(Reply),
    Watch(Viewer, Box<Subscription>),
    Observe(crate::store::roster::Roster, String),
}

async fn agent_reply(roster: &Roster, action: &AgentOp) -> Result<Reply> {
    Ok(Reply::Agents {
        agents: roster.control(action).await?,
        parent_waiting: roster.parent_waiting(),
    })
}

impl Viewer {
    async fn stream(
        mut self,
        io: &mut BufReader<LocalStream>,
        mut sub: Subscription,
        mut closing: watch::Receiver<bool>,
    ) -> Result<()> {
        let mut probe = [0; 1];
        let mut roster = self.session.roster.subscribe();
        loop {
            if let Some(session) = sub.snapshot.take() {
                send_reply(io.get_mut(), &Reply::Snapshot { session }).await?;
            }
            for event in sub.replay.drain(..) {
                send_reply(
                    io.get_mut(),
                    &Reply::Event {
                        session: self.id.clone(),
                        event,
                    },
                )
                .await?;
            }
            if self.interactive {
                roster.borrow_and_update();
                let agents = agent_reply(&self.session.roster, &AgentOp::Status).await?;
                send_reply(io.get_mut(), &agents).await?;
                send_reply(
                    io.get_mut(),
                    &Reply::Details {
                        session: self.id.clone(),
                        reset: true,
                        rows: std::mem::take(&mut sub.details),
                    },
                )
                .await?;
            }
            let connected = *self.updates.borrow_and_update();
            // A saved choice is historical when the session has no usable provider.
            let (model, effort) = if sub.models.is_empty() {
                (None, None)
            } else if let Some(choice) = sub.choice {
                (Some(choice.model), choice.effort)
            } else {
                (self.session.model.clone(), sub.effort)
            };
            send_reply(
                io.get_mut(),
                &Reply::Ready {
                    provider: self.session.provider_name.clone(),
                    providers: self.session.providers.clone(),
                    views: true,
                    protocol: Some(crate::protocol::SERVICE_PROTOCOL),
                    steering: true,
                    compaction: sub.compaction.clone(),
                    model,
                    models: sub.models,
                    effort,
                    workspace: sub.workspace,
                    directory: sub.directory,
                    session: self.id.clone(),
                    seq: sub.seq,
                    connected,
                },
            )
            .await?;
            loop {
                let reply = tokio::select! {
                    biased;
                    _ = closing.changed() => Reply::Closing,
                    _ = io.read(&mut probe) => return Ok(()),
                    reset=sub.reset.changed()=>{if reset.is_err(){bail!("session stopped");} break;},
                    result = sub.events.recv() => match result {
                        Ok(event) => Reply::Event { session: self.id.clone(), event },
                        Err(broadcast::error::RecvError::Lagged(_)) => break,
                        Err(broadcast::error::RecvError::Closed) => bail!("session stopped"),
                    },
                    _=roster.changed(), if self.interactive=>agent_reply(&self.session.roster, &AgentOp::Status).await?,
                    update=sub.updates.recv(), if self.interactive=>match update{
                        Ok(detail)=>Reply::Details{session:self.id.clone(),reset:false,rows:vec![detail]},
                        Err(broadcast::error::RecvError::Lagged(_))=>break,
                        Err(broadcast::error::RecvError::Closed)=>bail!("session stopped"),
                    },
                    update=sub.compaction_updates.recv()=>match update{
                        Ok(state)=>Reply::Compaction{session:self.id.clone(),state},
                        Err(broadcast::error::RecvError::Lagged(_))=>break,
                        Err(broadcast::error::RecvError::Closed)=>bail!("session stopped"),
                    },
                    _ = self.updates.changed() => Reply::Presence {
                        session: self.id.clone(), connected: *self.updates.borrow_and_update(),
                    },
                };
                send_reply(io.get_mut(), &reply).await?;
                if matches!(reply, Reply::Closing) {
                    return Ok(());
                }
            }
            // Our bounded broadcast ring wrapped. Never make a producer wait
            // for the viewer, or splice live deltas across the missing range.
            sub = self.session.subscribe(None, self.interactive).await?;
        }
    }
}

// A successful stop returns its stream for acknowledgement after all actors
// and the profile lock are released.
async fn serve_one(
    stream: LocalStream,
    hub: Arc<Mutex<Hub>>,
    mut closing: watch::Receiver<bool>,
) -> Result<Option<LocalStream>> {
    let mut io = BufReader::new(stream);
    let request = tokio::select! {
        _ = closing.changed() => return Ok(None),
        request = read_request(&mut io) => request,
    };
    let response = async {
        let req = request?;
        let mut state = hub.lock().await;
        let env = if let Some(root) = state.environment_root(&req).await? {
            drop(state);
            let env = crate::transport::request_environment(&mut io).await?;
            state = hub.lock().await;
            Some((root, env))
        } else {
            None
        };
        state.dispatch(req, env).await
    }
    .await;
    match response {
        Ok(Response::Browse(mut changes)) => {
            let mut probe = [0; 1];
            loop {
                changes.borrow_and_update();
                let reply = hub.lock().await.sessions(true).await?;
                send_reply(io.get_mut(), &reply).await?;
                tokio::select! {
                    _=closing.changed()=>break,
                    _=io.read(&mut probe)=>break,
                    result=changes.changed()=>if result.is_err(){break;},
                }
            }
        }
        Ok(Response::Observe(roster, name)) => {
            let (mut updates, saved) = roster.observe(&name).await?;
            let mut probe = [0u8; 1];
            loop {
                let reply = {
                    let current = updates.borrow_and_update();
                    let view = current
                        .as_ref()
                        .or(saved.as_ref())
                        .context("agent unavailable")?;
                    Reply::Preview {
                        snapshot: view.snapshot.clone(),
                        rows: view.details.rows.iter().cloned().collect(),
                    }
                };
                send_reply(io.get_mut(), &reply).await?;
                tokio::select! {
                    _=closing.changed()=>break,
                    _=io.read(&mut probe)=>break,
                    result=updates.changed()=>if result.is_err(){break;},
                }
            }
        }
        Ok(Response::Stop) => return Ok(Some(io.into_inner())),
        Ok(Response::Single(reply)) => send_reply(io.get_mut(), &reply).await?,
        Ok(Response::Watch(viewer, sub)) => {
            let id = viewer.id.clone();
            let result = viewer.stream(&mut io, *sub, closing).await;
            hub.lock().await.release(id, false).await;
            result?;
        }
        Err(error) => {
            send_reply(
                io.get_mut(),
                &Reply::Error {
                    message: error.to_string(),
                },
            )
            .await?
        }
    }
    Ok(None)
}

pub(crate) async fn serve(profile: Profile, detached: bool) -> Result<()> {
    let Some(owner) = Owner::acquire(&profile)? else {
        ensure!(detached, "xh server already running");
        return Ok(());
    };
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(windows)]
    let mut terminate = tokio::signal::windows::ctrl_break()?;
    let (stop, closing) = watch::channel(false);
    let provider = Provider::load(&profile.dir, detached)?;
    let hub = Arc::new(Mutex::new(
        Hub::open(&profile, stop.clone(), provider).await?,
    ));
    let listener = crate::transport::Listener::bind(&profile)
        .await
        .context("cannot bind local xh service")?;
    // Web setup errors must never make local sessions inaccessible.
    hub.lock().await.web.autostart().await;
    let mut connections = JoinSet::new();
    let mut tick = interval(Duration::from_secs(1));
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let stopped = loop {
        tokio::select! {
            _ = &mut interrupt => break None,
            _ = terminate.recv() => break None,
            _ = tick.tick() => if hub.lock().await.maintain(detached).await { break None; },
            Some(result) = connections.join_next() => {
                // Client disconnects never cancel a turn.
                if let Ok(Some(stream)) = result.context("client task failed")? {
                    break Some(stream);
                }
            }
            accepted = listener.incoming(), if connections.len() < MAX_CLIENTS => {
                let accepted = accepted?;
                let hub = hub.clone();
                let mut closing = closing.clone();
                connections.spawn(async move {
                    let stream = tokio::select! {
                        _ = closing.changed() => return Ok(None),
                        stream = accepted => stream?,
                    };
                    serve_one(stream, hub, closing).await
                });
            }
        }
    };
    stop.send_replace(true);
    drop(listener);
    hub.lock().await.web.stop().await;
    let _ = timeout(Duration::from_secs(1), connections.join_all()).await;
    for (_, live) in hub.lock().await.live.drain() {
        live.session.shutdown().await;
    }
    drop(hub);
    drop(owner);
    if let Some(mut stream) = stopped {
        send_reply(&mut stream, &Reply::stopped()).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn viewers_share_the_count_across_actor_replacement() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile {
            dir: tmp.path().to_owned(),
        };
        let model = crate::support::Loopback::start([]);
        model.configure(&profile.dir);
        let provider = Provider::load(&profile.dir, false)?;
        let mut hub = Hub::open(&profile, watch::channel(false).0, provider).await?;
        hub.store
            .create("s", "test", hub.provider.route(), None, None)
            .await?;
        let old = hub.watch("s".into(), None, false).await?;
        hub.live["s"].session.shutdown().await;
        assert!(hub.live["s"].session.is_closed());
        let new = hub.watch("s".into(), None, false).await?;
        assert_eq!(hub.connected(), 2);
        drop(new);
        hub.release("s".into(), true).await;
        assert_eq!(hub.connected(), 1);
        drop(old);
        assert_eq!(hub.connected(), 0);
        hub.live["s"].session.shutdown().await;
        Ok(())
    }
}
