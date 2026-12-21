//! Exactly one service owns a profile. Only dispatch holds the registry lock,
//! never a slow socket write or the execution of a turn.
use crate::{
    protocol::{Reply, Request},
    provider::Provider,
    session::{Session, Subscription},
    store::Store,
    transport::{Profile, read_request, send_reply, verify_peer},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    os::unix::fs::{FileTypeExt, OpenOptionsExt},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{Mutex, broadcast, watch},
    task::JoinSet,
    time::{Instant, interval, timeout},
};

const IDLE: Duration = Duration::from_secs(60);
const MAX_CLIENTS: usize = 128;

// Unlink only while we still hold the lock. A stale socket after SIGKILL
// may be removed only by the next lock holder.
struct Owner {
    _lock: File,
    socket: PathBuf,
}

impl Owner {
    fn acquire(profile: &Profile) -> Result<Option<Self>> {
        profile.prepare(true)?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(profile.dir.join("server.lock"))?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        let socket = profile.socket();
        match socket.symlink_metadata() {
            Ok(meta) => {
                ensure!(
                    meta.file_type().is_socket(),
                    "refusing to replace a non-socket at xh.sock"
                );
                fs::remove_file(&socket)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(Some(Self {
            _lock: lock,
            socket,
        }))
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        if self
            .socket
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            let _ = fs::remove_file(&self.socket);
        }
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
    provider: Provider,
    store: Store,
    live: HashMap<String, Live>,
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
        let mut hub = Self {
            provider,
            store,
            live: HashMap::new(),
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
            let session =
                Session::start(self.store.clone(), id.to_owned(), self.provider.clone()).await?;
            self.live.insert(
                id.to_owned(),
                Live {
                    session,
                    connected: watch::channel(0).0,
                },
            );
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

    async fn sessions(&self, preview: bool) -> Result<Reply> {
        let mut sessions = self.store.list(preview).await?;
        for summary in &mut sessions {
            summary.connected = self.live.get(&summary.id).map_or(0, Live::count);
        }
        Ok(Reply::Sessions { sessions })
    }

    async fn dispatch(&mut self, req: Request) -> Result<Response> {
        ensure!(!*self.closing.borrow(), "server is shutting down");
        self.last_active = Instant::now();
        Ok(Response::Single(match req {
            Request::Tree { session } => {
                let (seq, nodes, active) = self.store.tree(session).await?;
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
            Request::Agents { session, action } => Reply::Agents {
                agents: self
                    .session(&session)
                    .await?
                    .session
                    .roster
                    .control(&action)
                    .await?,
            },
            Request::Status => Reply::Server {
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
            Request::Start(init) => {
                self.check_subscriber_capacity()?;
                self.provider.check(init.route.as_ref())?;
                if let Some(choice) = &init.choice {
                    self.provider.validate_choice(choice)?;
                }
                let session = init.session.clone();
                self.store.start(init).await?;
                let result = self.watch(session.clone(), None, true).await;
                if result.is_err() {
                    self.store.discard_draft(session).await?;
                }
                return result;
            }
            Request::Create(init) => {
                self.provider.check(init.route.as_ref())?;
                let session = init.session.clone();
                self.store.reserve(init).await?;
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
                if let Some(live) = self.live.remove(&session) {
                    live.session.shutdown().await;
                }
                self.store.list_changes.send_replace(());
                Reply::Deleted { session }
            }
            Request::History { session, before } => {
                let turns = self.store.history(&session, before.as_deref()).await?;
                Reply::History { session, turns }
            }
            Request::Get { session, id } => {
                let turn = self
                    .store
                    .turn(&session, &id)
                    .await?
                    .context("unknown turn")?;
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
                Reply::ToolsSet { workspace }
            }
            Request::Select {
                session,
                route,
                choice,
            } => {
                self.provider.check(Some(&route))?;
                self.session(&session)
                    .await?
                    .session
                    .select(choice.clone())
                    .await?;
                Reply::Selected { choice }
            }
            Request::Steer {
                session,
                id,
                prompt,
                route,
            } => {
                self.provider.check(route.as_ref())?;
                self.session(&session)
                    .await?
                    .session
                    .steer(id.clone(), prompt)
                    .await?;
                Reply::Accepted { id }
            }
            Request::Submit {
                session,
                id,
                prompt,
                images,
                route,
            } => {
                self.provider.check(route.as_ref())?;
                let turn = self
                    .session(&session)
                    .await?
                    .session
                    .submit_images(id, prompt, images)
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
                match Session::start(self.store.clone(), id.clone(), self.provider.clone()).await {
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

enum Response {
    Stop,
    Browse(watch::Receiver<()>),
    Single(Reply),
    Watch(Viewer, Box<Subscription>),
    Observe(crate::store::roster::Roster, String),
}

impl Viewer {
    async fn stream(
        mut self,
        io: &mut BufReader<UnixStream>,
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
                let agents = self
                    .session
                    .roster
                    .control(&crate::protocol::AgentOp::Status)
                    .await?;
                send_reply(io.get_mut(), &Reply::Agents { agents }).await?;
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
            let (model, effort) = if self.session.models.is_empty() {
                (None, None)
            } else if let Some(choice) = sub.choice {
                (Some(choice.model), choice.effort)
            } else {
                (self.session.model.clone(), self.session.effort.clone())
            };
            send_reply(
                io.get_mut(),
                &Reply::Ready {
                    views: true,
                    large_images: true,
                    steering: true,
                    compaction: sub.compaction.clone(),
                    model,
                    models: self.session.models.clone(),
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
                    _=roster.changed(), if self.interactive=>Reply::Agents{agents:self.session.roster.control(&crate::protocol::AgentOp::Status).await?},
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

// A successful stop hands its socket back to the owner for acknowledgement
// after all actors and the profile lock are released.
async fn serve_one(
    stream: UnixStream,
    hub: Arc<Mutex<Hub>>,
    mut closing: watch::Receiver<bool>,
) -> Result<Option<UnixStream>> {
    verify_peer(&stream)?;
    let mut io = BufReader::new(stream);
    let request = tokio::select! {
        _ = closing.changed() => return Ok(None),
        request = read_request(&mut io) => request,
    };
    let response = match request {
        Ok(req) => hub.lock().await.dispatch(req).await,
        Err(e) => Err(e),
    };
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
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let (stop, closing) = watch::channel(false);
    let provider = Provider::load(&profile.dir, detached)?;
    let hub = Arc::new(Mutex::new(
        Hub::open(&profile, stop.clone(), provider).await?,
    ));
    let listener = UnixListener::bind(&owner.socket).context("cannot bind xh socket")?;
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
            accepted = listener.accept(), if connections.len() < MAX_CLIENTS => {
                let (stream, _) = accepted?;
                connections.spawn(serve_one(stream, hub.clone(), closing.clone()));
            }
        }
    };
    stop.send_replace(true);
    drop(listener);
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
