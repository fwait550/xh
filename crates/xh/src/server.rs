//! Exactly one service owns a profile. Only dispatch holds the registry lock,
//! never a slow socket write or the execution of a turn.
use crate::{
    protocol::{AgentOp, Reply, Request, ToolMode},
    provider::Provider,
    session::{Session, Subscription},
    store::{Store, roster::Roster},
    tools::shell::{Environment, Shell, Shells},
    transport::{
        MAX_IPC_FRAME, Profile, endpoint, read_ws_request, request_environment, send_ws_reply,
    },
};
use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::hmac;
use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message as WsMessage, WebSocket},
    },
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response as HttpResponse},
    routing::get,
};
use futures_util::SinkExt;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Mutex, Semaphore, broadcast, mpsc, watch},
    time::{Instant, interval, timeout},
};
use xh_protocol::auth::{AuthFlowPhase, AuthFlowView, AuthOp, AuthReply};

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

    fn auth_snapshot(&self) -> (PathBuf, Option<String>, Vec<String>) {
        (
            self.profile_dir.clone(),
            self.provider.route().map(|r| r.provider.clone()),
            self.provider.names(),
        )
    }

    async fn install_provider(&mut self, provider: Provider) {
        self.provider = provider;
        for live in self.live.values() {
            // A closed actor will pick up the new provider when reopened.
            if !live.session.is_closed() {
                let _ = live.session.refresh_models(self.provider.clone()).await;
            }
        }
    }

    async fn reload_auth_providers(&mut self) -> Result<(Option<String>, Vec<String>)> {
        let previous = self.provider.clone();
        let dir = self.profile_dir.clone();
        let provider =
            tokio::task::spawn_blocking(move || previous.reload_after_auth(&dir)).await??;
        self.install_provider(provider).await;
        Ok((
            self.provider.route().map(|r| r.provider.clone()),
            self.provider.names(),
        ))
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
                self.install_provider(provider).await;
                Reply::ModelsRefreshed
            }
            Request::Reload { .. } => bail!("reload requires a local terminal"),
            Request::Web { .. } => unreachable!("web requests are dispatched by Service"),
            Request::Auth { .. } => unreachable!("auth requests are dispatched by Service"),
            Request::Usage { .. } => unreachable!("usage requests are dispatched by Service"),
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
                data: crate::web::drafts::terminal(&self.store, session, text).await?,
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
                self.provider.for_route(init.route.as_ref())?;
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
            Request::History {
                session,
                agent,
                before,
            } => {
                let turns = match agent.as_deref() {
                    Some(agent) => {
                        self.store
                            .agent_history(&session, agent, before.as_deref())
                            .await?
                    }
                    None => {
                        let mut turns = self.store.history(&session, before.as_deref()).await?;
                        self.with_live_stats(&session, &mut turns).await?;
                        turns
                    }
                };
                Reply::History { session, turns }
            }
            Request::CompactionSummary { session, id } => {
                let summary = self.store.compaction_summary(&session, &id).await?;
                Reply::CompactionSummary {
                    session,
                    id,
                    summary,
                }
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
                agent,
                id,
                prompt,
                images,
                route,
            } => {
                self.provider.check(route.as_ref())?;
                let target = self.session(&session).await?.session.clone();
                self.shells.bind(&session, env);
                target.steer(id.clone(), agent, prompt, images).await?;
                Reply::Accepted { id }
            }
            Request::Submit {
                session,
                agent,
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
                    .submit_images(id, agent, prompt, images, max_requests)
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
        auto_stop && self.last_active.elapsed() >= IDLE
    }
}

#[derive(Clone)]
pub(crate) struct Service {
    hub: Arc<Mutex<Hub>>,
    store: Store,
    auth: Arc<crate::auth::AuthManager>,
    web: Arc<Mutex<crate::web::Gateway>>,
    closing: watch::Receiver<bool>,
}

pub(crate) enum ServiceOutput {
    Stop,
    Single(Box<Reply>),
    Stream(ReplyStream),
}

impl Service {
    fn new(hub: Hub, web: crate::web::Gateway, closing: watch::Receiver<bool>) -> Self {
        let store = hub.store.clone();
        let auth = Arc::new(crate::auth::AuthManager::new(hub.profile_dir.clone()));
        Self {
            hub: Arc::new(Mutex::new(hub)),
            store,
            auth,
            web: Arc::new(Mutex::new(web)),
            closing,
        }
    }

    async fn sync_after_flow(&self, profile_dir: &Path, flow: &mut AuthFlowView) -> Result<()> {
        if flow.phase == AuthFlowPhase::Completed {
            let lock = self.auth.sync_lock(&flow.flow_id).await;
            let mut synced = lock.lock().await;
            if !*synced {
                let dir = profile_dir.to_owned();
                let provider_id = flow.provider.clone();
                tokio::task::spawn_blocking(move || {
                    crate::provider::sync_settings_after_auth_change(&dir, Some(&provider_id))
                })
                .await??;
                let (active, available) = self.hub.lock().await.reload_auth_providers().await?;
                *synced = true;
                flow.active_provider = active;
                flow.available_providers = available;
                return Ok(());
            }
        }
        let (_, active, available) = self.hub.lock().await.auth_snapshot();
        flow.active_provider = active;
        flow.available_providers = available;
        Ok(())
    }

    async fn dispatch_auth(&self, action: AuthOp) -> Result<AuthReply> {
        let (profile_dir, active_provider, available_providers) = {
            let mut hub = self.hub.lock().await;
            ensure!(!*hub.closing.borrow(), "server is shutting down");
            hub.last_active = Instant::now();
            hub.auth_snapshot()
        };
        match action {
            AuthOp::Status => {
                let dir = profile_dir.clone();
                let configured_in_models_json = tokio::task::spawn_blocking(move || {
                    crate::provider::models_json_provider_ids(&dir)
                })
                .await??;
                self.auth.status(
                    active_provider,
                    available_providers,
                    &configured_in_models_json,
                )
            }
            AuthOp::Start {
                provider,
                method,
                domain,
            } => {
                let mut flow = self
                    .auth
                    .start(&provider, method.as_deref(), domain.as_deref())
                    .await?;
                self.sync_after_flow(&profile_dir, &mut flow).await?;
                Ok(AuthReply::Flow {
                    flow: Box::new(flow),
                })
            }
            AuthOp::Poll { flow_id } => {
                let mut flow = self.auth.poll(&flow_id).await?;
                self.sync_after_flow(&profile_dir, &mut flow).await?;
                Ok(AuthReply::Flow {
                    flow: Box::new(flow),
                })
            }
            AuthOp::Input { flow_id, input } => {
                let mut flow = self.auth.input(&flow_id, &input).await?;
                self.sync_after_flow(&profile_dir, &mut flow).await?;
                Ok(AuthReply::Flow {
                    flow: Box::new(flow),
                })
            }
            AuthOp::Cancel { flow_id } => self.auth.cancel(&flow_id).await,
            AuthOp::Logout { provider } => {
                let (canonical, removed, revoked) = self.auth.logout(&provider).await?;
                let (active, available) = if removed {
                    let dir = profile_dir.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::provider::sync_settings_after_auth_change(&dir, None)
                    })
                    .await??;
                    self.hub.lock().await.reload_auth_providers().await?
                } else {
                    (active_provider, available_providers)
                };
                Ok(AuthReply::LoggedOut {
                    provider: canonical,
                    removed,
                    revoked,
                    active_provider: active,
                    available_providers: available,
                })
            }
        }
    }

    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    async fn reload(&self, session: &str, env: Environment) -> Result<ServiceOutput> {
        let dir = {
            let mut hub = self.hub.lock().await;
            hub.session(session).await?;
            hub.profile_dir.clone()
        };
        // Never hold the registry lock while running login files. All fallible
        // preparation happens before changing the live registry or shell.
        let workspace = self.store.binding(session).await?.1;
        let path = crate::provider::shell_path(&dir)?;
        let (shell, env) = Shell::prepare_reload(workspace.as_ref(), env, path.clone()).await?;
        let provider = tokio::task::spawn_blocking(move || Provider::reload(&dir, &env)).await??;
        let mut hub = self.hub.lock().await;
        ensure!(!*hub.closing.borrow(), "server is shutting down");
        hub.session(session).await?;
        ensure!(
            self.store.binding(session).await?.1 == workspace,
            "Session mode changed. Retry /reload"
        );
        hub.shells.reload(session, path, shell);
        hub.install_provider(provider).await;
        Ok(ServiceOutput::Single(Box::new(Reply::Reloaded)))
    }

    pub(crate) async fn environment_root(&self, req: &Request) -> Result<Option<PathBuf>> {
        if req.shell_session().is_none() {
            return Ok(None);
        }
        self.hub.lock().await.environment_root(req).await
    }

    pub(crate) async fn dispatch(
        &self,
        req: Request,
        env: Option<(PathBuf, Environment)>,
    ) -> Result<ServiceOutput> {
        if let Request::Web { action, id } = req {
            {
                let mut hub = self.hub.lock().await;
                ensure!(!*hub.closing.borrow(), "server is shutting down");
                hub.last_active = Instant::now();
            }
            let data = self
                .web
                .lock()
                .await
                .manage(self, &action, id.as_deref())
                .await?;
            return Ok(ServiceOutput::Single(Box::new(Reply::Web { data })));
        }
        self.dispatch_hub(req, env).await
    }

    async fn dispatch_hub(
        &self,
        req: Request,
        env: Option<(PathBuf, Environment)>,
    ) -> Result<ServiceOutput> {
        ensure!(
            !matches!(req, Request::Web { .. }),
            "operation not allowed: web"
        );
        if let Request::Auth { action } = req {
            let data = self.dispatch_auth(action).await?;
            return Ok(ServiceOutput::Single(Box::new(Reply::Auth { data })));
        }
        if let Request::Usage { provider } = req {
            {
                let mut hub = self.hub.lock().await;
                ensure!(!*hub.closing.borrow(), "server is shutting down");
                hub.last_active = Instant::now();
            }
            let report = self.auth.usage(provider.as_deref()).await?;
            return Ok(ServiceOutput::Single(Box::new(Reply::Usage { report })));
        }
        let response = self.hub.lock().await.dispatch(req, env).await?;
        Ok(match response {
            Response::Stop => ServiceOutput::Stop,
            Response::Single(reply) => ServiceOutput::Single(Box::new(reply)),
            Response::Browse(changes) => ServiceOutput::Stream(ReplyStream::browse(
                self.hub.clone(),
                changes,
                self.closing.clone(),
            )),
            Response::Observe(roster, name) => {
                let (updates, saved) = roster.observe(&name).await?;
                ServiceOutput::Stream(ReplyStream::observe(updates, saved, self.closing.clone()))
            }
            Response::Watch(viewer, sub) => ServiceOutput::Stream(ReplyStream::watch(
                self.hub.clone(),
                viewer,
                sub,
                self.closing.clone(),
            )),
        })
    }

    pub(crate) async fn rpc(
        &self,
        req: Request,
        env: Option<(PathBuf, Environment)>,
    ) -> Result<Reply> {
        req.validate()?;
        match self.dispatch_hub(req, env).await? {
            ServiceOutput::Single(reply) => Ok(*reply),
            _ => bail!("expected single reply"),
        }
    }

    pub(crate) async fn stream(&self, req: Request) -> Result<ReplyStream> {
        req.validate()?;
        match self.dispatch_hub(req, None).await? {
            ServiceOutput::Stream(stream) => Ok(stream),
            _ => bail!("expected stream reply"),
        }
    }

    async fn maintain(&self, detached: bool) -> bool {
        let web_pinned = self.web.lock().await.pinned();
        self.hub
            .lock()
            .await
            .maintain(detached && !web_pinned)
            .await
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

pub(crate) struct ReplyStream(StreamKind);

enum StreamKind {
    Browse {
        hub: Arc<Mutex<Hub>>,
        changes: watch::Receiver<()>,
        closing: watch::Receiver<bool>,
        dirty: bool,
    },
    Observe {
        updates: watch::Receiver<Option<crate::store::feed::View>>,
        saved: Option<Box<crate::store::feed::View>>,
        closing: watch::Receiver<bool>,
        first: bool,
    },
    Watch(Box<WatchStream>),
}

enum WatchPhase {
    Sync,
    Live,
    Resubscribe,
    Closed,
}

struct WatchStream {
    hub: Arc<Mutex<Hub>>,
    id: String,
    viewer: Option<Viewer>,
    sub: Subscription,
    roster: watch::Receiver<bool>,
    closing: watch::Receiver<bool>,
    pending: VecDeque<Reply>,
    phase: WatchPhase,
    roster_dirty: bool,
    released: bool,
}

impl ReplyStream {
    fn browse(
        hub: Arc<Mutex<Hub>>,
        changes: watch::Receiver<()>,
        closing: watch::Receiver<bool>,
    ) -> Self {
        Self(StreamKind::Browse {
            hub,
            changes,
            closing,
            dirty: true,
        })
    }

    fn observe(
        updates: watch::Receiver<Option<crate::store::feed::View>>,
        saved: Option<crate::store::feed::View>,
        closing: watch::Receiver<bool>,
    ) -> Self {
        Self(StreamKind::Observe {
            updates,
            saved: saved.map(Box::new),
            closing,
            first: true,
        })
    }

    fn watch(
        hub: Arc<Mutex<Hub>>,
        viewer: Viewer,
        sub: Box<Subscription>,
        closing: watch::Receiver<bool>,
    ) -> Self {
        let id = viewer.id.clone();
        let roster = viewer.session.roster.subscribe();
        Self(StreamKind::Watch(Box::new(WatchStream {
            hub,
            id,
            viewer: Some(viewer),
            sub: *sub,
            roster,
            closing,
            pending: VecDeque::new(),
            phase: WatchPhase::Sync,
            roster_dirty: false,
            released: false,
        })))
    }

    pub(crate) async fn next(&mut self) -> Result<Option<Reply>> {
        match &mut self.0 {
            StreamKind::Browse {
                hub,
                changes,
                closing,
                dirty,
            } => {
                if !*dirty {
                    if *closing.borrow() {
                        return Ok(None);
                    }
                    tokio::select! {
                        _ = closing.changed() => return Ok(None),
                        result = changes.changed() => {
                            if result.is_err() {
                                return Ok(None);
                            }
                            *dirty = true;
                        }
                    }
                }
                changes.borrow_and_update();
                let reply = hub.lock().await.sessions(true).await?;
                *dirty = false;
                Ok(Some(reply))
            }
            StreamKind::Observe {
                updates,
                saved,
                closing,
                first,
            } => {
                if !*first {
                    if *closing.borrow() {
                        return Ok(None);
                    }
                    tokio::select! {
                        _ = closing.changed() => return Ok(None),
                        result = updates.changed() => {
                            if result.is_err() {
                                return Ok(None);
                            }
                        }
                    }
                }
                *first = false;
                let current = updates.borrow_and_update();
                let view = current
                    .as_ref()
                    .or(saved.as_deref())
                    .context("agent unavailable")?;
                Ok(Some(Reply::Preview {
                    snapshot: view.snapshot.clone(),
                    rows: view.details.rows.iter().cloned().collect(),
                }))
            }
            StreamKind::Watch(watch) => watch.next().await,
        }
    }

    pub(crate) async fn close(&mut self) {
        if let StreamKind::Watch(watch) = &mut self.0 {
            watch.close().await;
        }
    }
}

impl WatchStream {
    async fn next(&mut self) -> Result<Option<Reply>> {
        loop {
            if let Some(reply) = self.pending.pop_front() {
                return Ok(Some(reply));
            }
            match self.phase {
                WatchPhase::Closed => return Ok(None),
                WatchPhase::Resubscribe => {
                    let viewer = self.viewer.as_ref().context("watch closed")?;
                    // Our bounded broadcast ring wrapped. Never make a producer wait
                    // for the viewer, or splice live deltas across the missing range.
                    self.sub = viewer.session.subscribe(None, viewer.interactive).await?;
                    self.roster_dirty = false;
                    self.phase = WatchPhase::Sync;
                }
                WatchPhase::Sync => {
                    let viewer = self.viewer.as_mut().context("watch closed")?;
                    let agents = if viewer.interactive {
                        self.roster.borrow_and_update();
                        Some(agent_reply(&viewer.session.roster, &AgentOp::Status).await?)
                    } else {
                        None
                    };
                    if let Some(session) = self.sub.snapshot.take() {
                        self.pending.push_back(Reply::Snapshot { session });
                    }
                    for event in self.sub.replay.drain(..) {
                        self.pending.push_back(Reply::Event {
                            session: viewer.id.clone(),
                            event,
                        });
                    }
                    if let Some(agents) = agents {
                        self.pending.push_back(agents);
                        self.pending.push_back(Reply::Details {
                            session: viewer.id.clone(),
                            reset: true,
                            rows: std::mem::take(&mut self.sub.details),
                        });
                    }
                    let connected = *viewer.updates.borrow_and_update();
                    let models = std::mem::take(&mut self.sub.models);
                    let (provider, model, effort) = match self.sub.choice.take() {
                        Some(choice) => (choice.provider, Some(choice.model), choice.effort),
                        None => (None, None, None),
                    };
                    self.pending.push_back(Reply::Ready {
                        provider,
                        providers: std::mem::take(&mut self.sub.providers),
                        views: true,
                        protocol: Some(crate::protocol::SERVICE_PROTOCOL),
                        steering: true,
                        compaction: self.sub.compaction.clone(),
                        running_started_at_ms: self.sub.running_started_at_ms,
                        model,
                        models,
                        effort,
                        workspace: self.sub.workspace.take(),
                        directory: self.sub.directory.take(),
                        session: viewer.id.clone(),
                        seq: self.sub.seq,
                        connected,
                    });
                    if let Some(state) = self.sub.retry.take() {
                        self.pending.push_back(Reply::Retry {
                            session: viewer.id.clone(),
                            state: Some(state),
                        });
                    }
                    self.phase = WatchPhase::Live;
                }
                WatchPhase::Live => {
                    if *self.closing.borrow() {
                        self.phase = WatchPhase::Closed;
                        return Ok(Some(Reply::Closing));
                    }
                    let viewer = self.viewer.as_mut().context("watch closed")?;
                    if self.roster_dirty {
                        let reply = agent_reply(&viewer.session.roster, &AgentOp::Status).await?;
                        self.roster_dirty = false;
                        return Ok(Some(reply));
                    }
                    let interactive = viewer.interactive;
                    let id = &viewer.id;
                    tokio::select! {
                        biased;
                        _ = self.closing.changed() => {
                            self.phase = WatchPhase::Closed;
                            return Ok(Some(Reply::Closing));
                        }
                        reset = self.sub.reset.changed() => {
                            if reset.is_err() {
                                bail!("session stopped");
                            }
                            self.phase = WatchPhase::Resubscribe;
                        }
                        result = self.sub.events.recv() => match result {
                            Ok(event) => return Ok(Some(Reply::Event { session: id.clone(), event })),
                            Err(broadcast::error::RecvError::Lagged(_)) => self.phase = WatchPhase::Resubscribe,
                            Err(broadcast::error::RecvError::Closed) => bail!("session stopped"),
                        },
                        _ = self.roster.changed(), if interactive => {
                            self.roster_dirty = true;
                        }
                        update = self.sub.updates.recv(), if interactive => match update {
                            Ok(detail) => return Ok(Some(Reply::Details { session: id.clone(), reset: false, rows: vec![detail] })),
                            Err(broadcast::error::RecvError::Lagged(_)) => self.phase = WatchPhase::Resubscribe,
                            Err(broadcast::error::RecvError::Closed) => bail!("session stopped"),
                        },
                        update = self.sub.compaction_updates.recv() => match update {
                            Ok(state) => return Ok(Some(Reply::Compaction { session: id.clone(), state })),
                            Err(broadcast::error::RecvError::Lagged(_)) => self.phase = WatchPhase::Resubscribe,
                            Err(broadcast::error::RecvError::Closed) => bail!("session stopped"),
                        },
                        update = self.sub.retry_updates.recv() => match update {
                            Ok(state) => return Ok(Some(Reply::Retry { session: id.clone(), state })),
                            Err(broadcast::error::RecvError::Lagged(_)) => self.phase = WatchPhase::Resubscribe,
                            Err(broadcast::error::RecvError::Closed) => bail!("session stopped"),
                        },
                        _ = viewer.updates.changed() => {
                            return Ok(Some(Reply::Presence {
                                session: id.clone(),
                                connected: *viewer.updates.borrow_and_update(),
                            }));
                        }
                    }
                }
            }
        }
    }

    async fn close(&mut self) {
        self.viewer.take();
        if !self.released {
            self.released = true;
            self.hub.lock().await.release(self.id.clone(), false).await;
        }
    }
}

impl Drop for WatchStream {
    fn drop(&mut self) {
        // Drop Viewer first so connected count decrements before release() runs.
        self.viewer.take();
        if !self.released {
            self.released = true;
            let hub = self.hub.clone();
            let id = std::mem::take(&mut self.id);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    hub.lock().await.release(id, false).await;
                });
            }
        }
    }
}

#[derive(Clone)]
struct IpcState {
    key: hmac::Key,
    service: Service,
    permits: Arc<Semaphore>,
    stop_tx: mpsc::Sender<WebSocket>,
}

fn ipc_router(state: IpcState) -> Router {
    Router::new()
        .route(endpoint::IPC_PATH, get(ipc_upgrade))
        .with_state(state)
}

async fn ipc_upgrade(
    State(state): State<IpcState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> HttpResponse {
    let Some(client_nonce) = headers
        .get(endpoint::HEADER_NONCE)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| endpoint::decode_hex32(text).ok())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if *state.service.closing.borrow() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let Ok(permit) = state.permits.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Ok(server_nonce) = endpoint::random_nonce() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let server_proof = endpoint::sign_proof(&state.key, b"server", &client_nonce, &server_nonce);
    let mut response = upgrade
        .max_message_size(MAX_IPC_FRAME)
        .max_frame_size(MAX_IPC_FRAME)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _ = serve_one(
                socket,
                state.service,
                state.key,
                client_nonce,
                server_nonce,
                state.stop_tx,
            )
            .await;
        });
    let response_headers = response.headers_mut();
    response_headers.insert(
        HeaderName::from_static(endpoint::HEADER_NONCE),
        HeaderValue::from_str(&endpoint::encode_hex32(&server_nonce)).unwrap(),
    );
    response_headers.insert(
        HeaderName::from_static(endpoint::HEADER_PROOF),
        HeaderValue::from_str(&endpoint::encode_hex32(&server_proof)).unwrap(),
    );
    response
}

async fn verify_client_proof(
    socket: &mut WebSocket,
    key: &hmac::Key,
    client_nonce: &endpoint::Nonce,
    server_nonce: &endpoint::Nonce,
) -> Result<()> {
    let frame = timeout(endpoint::HANDSHAKE, socket.recv())
        .await
        .context("client handshake timed out")?
        .context("client disconnected during handshake")?
        .context("invalid client handshake frame")?;
    let WsMessage::Binary(bytes) = frame else {
        bail!("expected binary client proof");
    };
    ensure!(bytes.len() == 32, "invalid client proof length");
    endpoint::verify_proof(key, b"client", client_nonce, server_nonce, &bytes)
}

// A successful stop hands its socket back for acknowledgement after all actors,
// server.json and the profile lock are released.
async fn serve_one(
    mut socket: WebSocket,
    service: Service,
    key: hmac::Key,
    client_nonce: endpoint::Nonce,
    server_nonce: endpoint::Nonce,
    stop_tx: mpsc::Sender<WebSocket>,
) -> Result<()> {
    let mut closing = service.closing.clone();
    let verified = tokio::select! {
        _ = closing.wait_for(|closed| *closed) => return Ok(()),
        result = verify_client_proof(&mut socket, &key, &client_nonce, &server_nonce) => result,
    };
    if verified.is_err() {
        return Ok(());
    }
    let request = tokio::select! {
        _ = closing.wait_for(|closed| *closed) => return Ok(()),
        request = read_ws_request(&mut socket) => request,
    };
    let response = async {
        let req = request?;
        if let Request::Reload { session } = req {
            let env = request_environment(&mut socket).await?;
            return service.reload(&session, env).await;
        }
        let env = if let Some(root) = service.environment_root(&req).await? {
            let env = tokio::select! {
                _ = closing.wait_for(|closed| *closed) => bail!("server closing"),
                env = request_environment(&mut socket) => env?,
            };
            Some((root, env))
        } else {
            None
        };
        service.dispatch(req, env).await
    }
    .await;
    match response {
        Ok(ServiceOutput::Stop) => {
            let _ = stop_tx.try_send(socket);
            return Ok(());
        }
        Ok(ServiceOutput::Single(reply)) => {
            send_ws_reply(&mut socket, &reply).await?;
            let _ = timeout(
                Duration::from_millis(200),
                socket.send(WsMessage::Close(None)),
            )
            .await;
        }
        Ok(ServiceOutput::Stream(mut replies)) => {
            let result: Result<()> = async {
                loop {
                    let next = tokio::select! {
                        biased;
                        frame = socket.recv() => match frame {
                            Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => continue,
                            _ => break,
                        },
                        next = replies.next() => next?,
                    };
                    let Some(reply) = next else {
                        break;
                    };
                    let is_closing = matches!(reply, Reply::Closing);
                    send_ws_reply(&mut socket, &reply).await?;
                    if is_closing {
                        let _ = timeout(
                            Duration::from_millis(200),
                            socket.send(WsMessage::Close(None)),
                        )
                        .await;
                        break;
                    }
                }
                Ok(())
            }
            .await;
            replies.close().await;
            result?;
        }
        Err(error) => {
            send_ws_reply(
                &mut socket,
                &Reply::Error {
                    message: error.to_string(),
                },
            )
            .await?;
            let _ = timeout(
                Duration::from_millis(200),
                socket.send(WsMessage::Close(None)),
            )
            .await;
        }
    }
    Ok(())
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
    let hub = Hub::open(&profile, stop.clone(), provider).await?;
    let service = Service::new(
        hub,
        crate::web::Gateway::new(profile.clone()),
        closing.clone(),
    );
    let listener = crate::transport::Listener::bind(&profile)
        .await
        .context("cannot bind local xh service")?;
    let (tcp, key, endpoint_guard) = listener.into_parts();
    // Web setup errors must never make local sessions inaccessible.
    service.web.lock().await.autostart(service.clone()).await;
    let (stop_tx, mut stop_rx) = mpsc::channel::<WebSocket>(1);
    let permits = Arc::new(Semaphore::new(MAX_CLIENTS));
    let app = ipc_router(IpcState {
        key,
        service: service.clone(),
        permits: permits.clone(),
        stop_tx,
    });
    let mut shutdown_rx = closing.clone();
    let mut server_task = tokio::spawn(async move {
        let _ = axum::serve(tcp, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.wait_for(|closed| *closed).await;
            })
            .await;
    });
    let mut tick = interval(Duration::from_secs(1));
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let stopped = loop {
        tokio::select! {
            _ = &mut interrupt => break None,
            _ = terminate.recv() => break None,
            _ = tick.tick() => if service.maintain(detached).await { break None; },
            stopped = stop_rx.recv() => break stopped,
        }
    };
    stop.send_replace(true);
    drop(endpoint_guard);
    if timeout(Duration::from_secs(1), &mut server_task)
        .await
        .is_err()
    {
        server_task.abort();
    }
    service.web.lock().await.stop().await;
    let _ = timeout(
        Duration::from_secs(1),
        permits.acquire_many(MAX_CLIENTS as u32),
    )
    .await;
    for (_, live) in service.hub.lock().await.live.drain() {
        live.session.shutdown().await;
    }
    drop(service);
    drop(owner);
    if let Some(mut socket) = stopped {
        send_ws_reply(&mut socket, &Reply::stopped()).await?;
        let _ = socket.close().await;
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

    #[tokio::test]
    async fn service_watch_stream_releases_draft_on_close_and_drop() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile {
            dir: tmp.path().to_owned(),
        };
        let model = crate::support::Loopback::start([]);
        model.configure(&profile.dir);
        let provider = Provider::load(&profile.dir, false)?;
        let route = provider.route().cloned();
        let (stop, closing) = watch::channel(false);
        let hub = Hub::open(&profile, stop.clone(), provider).await?;
        let service = Service::new(hub, crate::web::Gateway::new(profile.clone()), closing);

        let Reply::Sessions { sessions } = service.rpc(Request::List, None).await? else {
            panic!("expected sessions reply");
        };
        assert!(sessions.is_empty());

        let init = |id: &str| crate::protocol::NewSession {
            session: id.into(),
            title: "Draft".into(),
            route: route.clone(),
            workspace: None,
            directory: None,
            choice: None,
        };

        // Explicit close() drops Viewer before releasing unsubmitted draft.
        let ServiceOutput::Stream(mut stream) = service
            .dispatch(Request::Start(init("draft-close")), None)
            .await?
        else {
            panic!("expected watch stream");
        };
        let mut saw_ready = false;
        while let Some(reply) = stream.next().await? {
            if let Reply::Ready { connected, .. } = reply {
                assert_eq!(connected, 1);
                saw_ready = true;
                break;
            }
        }
        assert!(saw_ready);
        assert_eq!(service.hub.lock().await.connected(), 1);
        stream.close().await;
        assert_eq!(service.hub.lock().await.connected(), 0);
        assert!(service.hub.lock().await.store.list(false).await?.is_empty());

        // Implicit Drop also decrements connected synchronously and discards draft.
        let ServiceOutput::Stream(mut stream) = service
            .dispatch(Request::Start(init("draft-drop")), None)
            .await?
        else {
            panic!("expected watch stream");
        };
        while let Some(reply) = stream.next().await? {
            if matches!(reply, Reply::Ready { .. }) {
                break;
            }
        }
        assert_eq!(service.hub.lock().await.connected(), 1);
        drop(stream);
        assert_eq!(service.hub.lock().await.connected(), 0);
        // Yield so the spawned release task runs to completion.
        for _ in 0..20 {
            if service.hub.lock().await.store.list(false).await?.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(service.hub.lock().await.store.list(false).await?.is_empty());

        // Browse stream yields initial sessions and terminates cleanly on shutdown.
        let mut browse = service.stream(Request::Browse).await?;
        assert!(matches!(browse.next().await?, Some(Reply::Sessions { .. })));
        stop.send_replace(true);
        assert!(browse.next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn ipc_upgrade_validates_nonce_and_enforces_capacity() -> Result<()> {
        use tokio_tungstenite::{
            client_async,
            tungstenite::{Error as WsError, client::IntoClientRequest},
        };

        let tmp = tempfile::tempdir()?;
        let profile = Profile {
            dir: tmp.path().to_owned(),
        };
        let model = crate::support::Loopback::start([]);
        model.configure(&profile.dir);
        let provider = Provider::load(&profile.dir, false)?;
        let (stop, closing) = watch::channel(false);
        let hub = Hub::open(&profile, stop.clone(), provider).await?;
        let service = Service::new(hub, crate::web::Gateway::new(profile.clone()), closing);
        let key_bytes = endpoint::random_nonce()?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, &key_bytes);
        let permits = Arc::new(Semaphore::new(1));
        let (stop_tx, _stop_rx) = mpsc::channel(1);
        let app = ipc_router(IpcState {
            key,
            service,
            permits: permits.clone(),
            stop_tx,
        });
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let url = format!("ws://{addr}{}", endpoint::IPC_PATH);

        // Missing x-xh-nonce -> 400 Bad Request without upgrading.
        let tcp = tokio::net::TcpStream::connect(addr).await?;
        let req = url.as_str().into_client_request()?;
        let err = client_async(req, tcp).await.unwrap_err();
        assert!(
            matches!(err, WsError::Http(resp) if resp.status() == StatusCode::BAD_REQUEST),
            "expected 400 for missing nonce"
        );

        // Malformed x-xh-nonce -> 400 Bad Request without upgrading.
        let tcp = tokio::net::TcpStream::connect(addr).await?;
        let mut req = url.as_str().into_client_request()?;
        req.headers_mut()
            .insert(endpoint::HEADER_NONCE, HeaderValue::from_static("not-hex"));
        let err = client_async(req, tcp).await.unwrap_err();
        assert!(
            matches!(err, WsError::Http(resp) if resp.status() == StatusCode::BAD_REQUEST),
            "expected 400 for malformed nonce"
        );

        // Exhaust capacity -> 503 Service Unavailable without upgrading.
        let held = permits.clone().acquire_owned().await?;
        let tcp = tokio::net::TcpStream::connect(addr).await?;
        let mut req = url.as_str().into_client_request()?;
        let nonce = endpoint::encode_hex32(&endpoint::random_nonce()?);
        req.headers_mut()
            .insert(endpoint::HEADER_NONCE, HeaderValue::from_str(&nonce)?);
        let err = client_async(req, tcp).await.unwrap_err();
        assert!(
            matches!(err, WsError::Http(resp) if resp.status() == StatusCode::SERVICE_UNAVAILABLE),
            "expected 503 at capacity"
        );
        drop(held);

        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn service_auth_login_and_logout_updates_live_session_providers() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile {
            dir: tmp.path().to_owned(),
        };
        let provider = Provider::load(&profile.dir, false)?;
        let (stop, closing) = watch::channel(false);
        let hub = Hub::open(&profile, stop.clone(), provider).await?;
        let service = Service::new(hub, crate::web::Gateway::new(profile.clone()), closing);

        // Start a watch stream on an empty profile with no providers.
        let init = crate::protocol::NewSession {
            session: "auth-live".into(),
            title: "Draft".into(),
            route: None,
            workspace: None,
            directory: None,
            choice: None,
        };
        let ServiceOutput::Stream(mut stream) =
            service.dispatch(Request::Start(init), None).await?
        else {
            panic!("expected watch stream");
        };
        while let Some(reply) = stream.next().await? {
            if let Reply::Ready { providers, .. } = reply {
                assert!(providers.is_empty());
                break;
            }
        }

        // Sign in via API key through Service::rpc (same path used by Web UI & CLI).
        let Reply::Auth {
            data: AuthReply::Flow { flow },
        } = service
            .rpc(
                Request::Auth {
                    action: AuthOp::Start {
                        provider: "anthropic".into(),
                        method: Some("api_key".into()),
                        domain: None,
                    },
                },
                None,
            )
            .await?
        else {
            panic!("expected auth flow");
        };
        assert_eq!(flow.phase, AuthFlowPhase::PromptSecret);

        let Reply::Auth {
            data: AuthReply::Flow { flow },
        } = service
            .rpc(
                Request::Auth {
                    action: AuthOp::Input {
                        flow_id: flow.flow_id,
                        input: "sk-ant-test-key".into(),
                    },
                },
                None,
            )
            .await?
        else {
            panic!("expected completed auth flow");
        };
        assert_eq!(flow.phase, AuthFlowPhase::Completed);
        assert_eq!(flow.active_provider.as_deref(), Some("anthropic"));
        assert_eq!(flow.available_providers, vec!["anthropic"]);

        // Live watch stream receives an updated Ready with providers=["anthropic"].
        let mut saw_updated = false;
        while let Some(reply) = stream.next().await? {
            if let Reply::Ready { providers, .. } = reply {
                assert_eq!(providers, vec!["anthropic"]);
                saw_updated = true;
                break;
            }
        }
        assert!(saw_updated);

        // Logout clears active provider and broadcasts empty providers list.
        let Reply::Auth {
            data:
                AuthReply::LoggedOut {
                    provider,
                    removed,
                    active_provider,
                    available_providers,
                    ..
                },
        } = service
            .rpc(
                Request::Auth {
                    action: AuthOp::Logout {
                        provider: "claude".into(),
                    },
                },
                None,
            )
            .await?
        else {
            panic!("expected logged out reply");
        };
        assert_eq!(provider, "anthropic");
        assert!(removed);
        assert_eq!(active_provider, None);
        assert!(available_providers.is_empty());

        let mut saw_cleared = false;
        while let Some(reply) = stream.next().await? {
            if let Reply::Ready { providers, .. } = reply {
                assert!(providers.is_empty());
                saw_cleared = true;
                break;
            }
        }
        assert!(saw_cleared);

        stream.close().await;
        stop.send_replace(true);
        Ok(())
    }
}
