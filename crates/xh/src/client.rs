mod resume;
use crate::{
    new_id,
    protocol::{
        Change, Choice, ImageData, NewSession, Reply, Request, Snapshot, Status, Turn, safe_text,
    },
    transport::{self, Profile, rpc},
    ui::{Action, AuthCommand, Load, Terminal},
};
use anyhow::{Context, Result, bail, ensure};
use resume::Selection;
use std::{
    io::{self, Write},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};
use xh_protocol::auth::{AuthFlowPhase, AuthFlowView, AuthOp, AuthReply};

pub(crate) async fn create(profile: &Profile, start: NewSession) -> Result<String> {
    let session = start.session.clone();
    let Reply::Created { session: id } = rpc(profile, Request::Create(start), true).await? else {
        bail!("expected session ID")
    };
    ensure!(id == session, "unexpected new session ID");
    Ok(session)
}

async fn select_model(profile: &Profile, session: &str, choice: Choice) -> Result<Choice> {
    let route = crate::provider::configured_route(&profile.dir)?;
    let request = Request::Select {
        session: session.to_owned(),
        route,
        choice,
    };
    let Reply::Selected { choice } = rpc(profile, request, true).await? else {
        bail!("Unexpected model selection response")
    };
    Ok(choice)
}

pub(crate) async fn submit(
    profile: &Profile,
    session: &str,
    id: &str,
    prompt: String,
    max_requests: Option<u32>,
) -> Result<Turn> {
    submit_images(profile, session, id, None, prompt, Vec::new(), max_requests).await
}

async fn submit_images(
    profile: &Profile,
    session: &str,
    id: &str,
    agent: Option<String>,
    prompt: String,
    images: Vec<ImageData>,
    max_requests: Option<u32>,
) -> Result<Turn> {
    let request = Request::Submit {
        route: Some(crate::provider::configured_route(&profile.dir)?),
        session: session.into(),
        agent,
        id: id.into(),
        prompt,
        images,
        max_requests,
    };
    let Reply::Turn { turn, .. } = rpc(profile, request, true)
        .await
        .with_context(|| format!("session {session}, request {id}"))?
    else {
        bail!("expected a turn")
    };
    Ok(turn)
}

#[cfg(not(test))]
const FOLLOW_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const FOLLOW_TIMEOUT: Duration = Duration::from_millis(200);

async fn retry(attempts: &mut u32, error: anyhow::Error) -> Result<()> {
    if *attempts >= 3 {
        return Err(error);
    }
    *attempts += 1;
    sleep(Duration::from_millis(100 * u64::from(*attempts))).await;
    Ok(())
}

/// Reconnect only the subscription. Never resubmit an operation merely
/// because a connection went away. Frames are acknowledged in channel order.
async fn follow(
    profile: Profile,
    session: String,
    mut cursor: Option<u64>,
    interactive: bool,
    mut start: Option<NewSession>,
    tx: &mpsc::Sender<Result<Reply>>,
) -> Result<()> {
    let mut attempts = 0;
    loop {
        // A retry can only reattach. It must never create a replacement chat.
        let request = if let Some(init) = start.take() {
            Request::Start(init)
        } else {
            Request::Watch {
                interactive,
                session: session.clone(),
                after: cursor,
            }
        };
        // Unit tests bind and drop a local listener instead of spawning a service.
        let creating = matches!(request, Request::Start(_));
        let connection = transport::open(&profile, &request, cfg!(not(test)))
            .await
            .and_then(|conn| conn.context("server unavailable"));
        let mut conn = match connection {
            Ok(conn) => conn,
            Err(error) if creating => return Err(error),
            Err(error) => {
                retry(&mut attempts, error).await?;
                continue;
            }
        };
        let mut ready = false;
        loop {
            let result = if ready {
                transport::read_reply(&mut conn).await
            } else {
                match timeout(FOLLOW_TIMEOUT, transport::read_reply(&mut conn)).await {
                    Ok(result) => result,
                    Err(_) => Err(anyhow::anyhow!("session did not respond")),
                }
            };
            let frame = match result {
                Ok(reply) => reply,
                Err(error) => {
                    retry(&mut attempts, error).await?;
                    break;
                }
            };
            match &frame {
                Reply::Agents { .. } if interactive => (),
                Reply::Error { message } => bail!("{message}"),
                Reply::Closing => return Ok(()),
                Reply::Snapshot { session: snapshot } if snapshot.id == session => {
                    cursor = Some(snapshot.seq)
                }
                Reply::Event { session: id, event } if id == &session => {
                    ensure!(
                        cursor.and_then(|c| c.checked_add(1)) == Some(event.seq),
                        "gap in session history"
                    );
                    cursor = Some(event.seq);
                }
                Reply::Ready {
                    session: id,
                    seq,
                    protocol,
                    ..
                } if id == &session => {
                    ensure!(
                        !interactive || *protocol == Some(crate::protocol::SERVICE_PROTOCOL),
                        crate::protocol::RESTART_SERVER
                    );
                    ensure!(cursor == Some(*seq), "incomplete session history");
                    ready = true;
                    attempts = 0;
                }
                Reply::Presence { session: id, .. }
                | Reply::Details { session: id, .. }
                | Reply::Compaction { session: id, .. }
                | Reply::Retry { session: id, .. }
                    if id == &session => {}
                _ => bail!("unexpected session response"),
            }
            if tx.send(Ok(frame)).await.is_err() {
                return Ok(());
            }
        }
    }
}

fn watch(
    profile: &Profile,
    session: &str,
    after: Option<u64>,
    interactive: bool,
    start: Option<NewSession>,
) -> mpsc::Receiver<Result<Reply>> {
    let (tx, rx) = mpsc::channel(32);
    let profile = profile.clone();
    let session = session.to_owned();
    tokio::spawn(async move {
        tokio::select! {
            _ = tx.closed() => (),
            result = follow(profile, session, after,interactive, start, &tx) => if let Err(err) = result {
                let _ = tx.send(Err(err)).await;
            },
        }
    });
    rx
}

pub(crate) async fn wait_for_turn(profile: &Profile, session: &str, id: &str) -> Result<Turn> {
    let mut rx = watch(profile, session, None, false, None);
    while let Some(frame) = rx.recv().await {
        match frame? {
            Reply::Snapshot { session: view } => {
                if let Some(turn) = view.turns.into_iter().find(|t| t.id == id) {
                    if turn.status.is_finished() {
                        return Ok(turn);
                    }
                    continue;
                }
            }
            Reply::Event { event, .. } => match event.change {
                Change::Withdrawn { id: removed, .. } if removed == id => {
                    bail!("queued message was recalled")
                }
                Change::Finished { id: done, .. } if done == id => {}
                _ => continue,
            },
            _ => continue,
        }
        let req = Request::Get {
            session: session.into(),
            id: id.into(),
        };
        if let Reply::Turn { turn, .. } = rpc(profile, req, true).await?
            && turn.status.is_finished()
        {
            return Ok(turn);
        }
    }
    bail!("service stopped while waiting for turn {id}")
}

pub(crate) async fn attach(
    profile: &Profile,
    session: String,
    after: Option<u64>,
    terminal: bool,
    json: bool,
) -> Result<()> {
    if terminal {
        return interactive(profile, Entry::Open(session)).await;
    }
    let mut rx = watch(profile, &session, after, false, None);
    while let Some(frame) = rx.recv().await {
        let reply = frame?;
        let mut out = io::stdout().lock();
        if json {
            writeln!(out, "{}", serde_json::to_string(&reply)?)?;
        } else {
            match reply {
                Reply::Snapshot { session } => {
                    writeln!(out, "xh · {} · {}", session.id, safe_text(&session.title))?;
                    for turn in session.turns {
                        for step in turn.visible_tools() {
                            writeln!(out, "[{step}]")?;
                        }
                        writeln!(
                            out,
                            "[{}] > {}\n{}",
                            turn.outcome(),
                            safe_text(&turn.prompt),
                            safe_text(&turn.transcript())
                        )?;
                    }
                }
                Reply::Event { event, .. } => match event.change {
                    Change::ToolsChanged { workspace } => {
                        writeln!(out, "[mode {}]", workspace.mode.label())?
                    }
                    Change::Selected { choice } => {
                        let label = match &choice.provider {
                            Some(provider) if !provider.is_empty() => {
                                format!("[{}] {}", safe_text(provider), safe_text(&choice.model))
                            }
                            _ => safe_text(&choice.model),
                        };
                        writeln!(
                            out,
                            "[model {label} · {}]",
                            safe_text(choice.effort.as_deref().unwrap_or("default"))
                        )?
                    }
                    Change::Guided { .. } => (),
                    Change::Queued { agent, prompt, .. } => {
                        if let Some(agent) = agent {
                            writeln!(out, "\n> @{} · {}", safe_text(&agent), safe_text(&prompt))?
                        } else {
                            writeln!(out, "\n> {}", safe_text(&prompt))?
                        }
                    }
                    Change::Withdrawn { id, .. } => writeln!(out, "[{id} recalled]")?,
                    Change::Started { id } => writeln!(out, "[{id} running]")?,
                    Change::Usage { .. } => (),
                    Change::Tool { ref step, .. } if step.is_worker() => (),
                    Change::Tool { step, .. } => writeln!(out, "[{step}]")?,
                    Change::Delta { text, .. } => write!(out, "{}", safe_text(&text))?,
                    Change::Finished {
                        id, status, error, ..
                    } => {
                        let outcome = crate::protocol::format_outcome(status, error.as_deref());
                        writeln!(out, "\n[{id} {outcome}]")?;
                    }
                },
                Reply::Ready { connected, .. } | Reply::Presence { connected, .. } => {
                    writeln!(out, "[{connected} connected]")?
                }
                Reply::Compaction { state, .. }
                    if state.phase != crate::protocol::CompactionPhase::Idle =>
                {
                    writeln!(
                        out,
                        "[compaction {} {}%]",
                        state.phase.label().to_lowercase(),
                        state.percent
                    )?
                }
                Reply::Retry {
                    state: Some(retry), ..
                } => {
                    let delay = crate::provider::retry::format_delay(retry.delay_ms);
                    writeln!(
                        out,
                        "[retry {}/{} in {delay}: {}]",
                        retry.attempt, retry.max_attempts, retry.reason
                    )?
                }
                _ => (),
            }
        }
        out.flush()?;
    }
    Ok(())
}

fn subscribe(profile: &Profile, request: Request, launch: bool) -> mpsc::Receiver<Result<Reply>> {
    let (tx, rx) = mpsc::channel(1);
    let profile = profile.clone();
    tokio::spawn(async move {
        let follow = async {
            // Observe is a read-only stream of complete snapshots. A dropped
            // connection can be reopened without replaying any worker action.
            let mut retries = 0;
            loop {
                let stream = async {
                    let mut conn = transport::open(&profile, &request, launch)
                        .await?
                        .context("service unavailable")?;
                    loop {
                        let reply = transport::read_reply(&mut conn).await?;
                        let failed = matches!(reply, Reply::Error { .. });
                        if tx.send(Ok(reply)).await.is_err() || failed {
                            return Ok::<(), anyhow::Error>(());
                        }
                    }
                }
                .await;
                if stream.is_ok() || !matches!(request, Request::Observe { .. }) || retries == 3 {
                    return stream;
                }
                retries += 1;
                sleep(Duration::from_millis(150 * retries)).await;
            }
        };
        tokio::select! {_ = tx.closed()=>(), result=follow=>if let Err(e)=result {let _=tx.send(Err(e)).await;}}
    });
    rx
}

#[derive(Clone, PartialEq, Eq)]
struct Pending {
    id: String,
    agent: Option<String>,
    prompt: String,
    images: Vec<ImageData>,
}

#[allow(clippy::too_many_arguments)]
async fn send_prompt(
    profile: &Profile,
    terminal: &mut Terminal,
    session: &str,
    pending: &mut Option<Pending>,
    live: bool,
    agent: Option<String>,
    prompt: String,
    images: Vec<ImageData>,
    notice: &mut String,
) {
    let id = pending
        .take()
        .filter(|previous| {
            previous.agent == agent && previous.prompt == prompt && previous.images == images
        })
        .map_or_else(new_id, |previous| previous.id);
    let result = if live {
        async {
            let req = Request::Steer {
                session: session.to_owned(),
                agent: agent.clone(),
                id: id.clone(),
                prompt: prompt.clone(),
                images: images.clone(),
                route: Some(crate::provider::configured_route(&profile.dir)?),
            };
            let ack = rpc(profile, req, true).await?;
            ensure!(
                matches!(ack, Reply::Accepted { id: actual } if actual == id),
                "Missing input acknowledgement"
            );
            Ok(())
        }
        .await
    } else {
        submit_images(
            profile,
            session,
            &id,
            agent.clone(),
            prompt.clone(),
            images.clone(),
            None,
        )
        .await
        .map(|_| ())
    };
    match result {
        Ok(_) => notice.clear(),
        Err(error) => {
            terminal.restore_draft(prompt.clone(), images.clone());
            *pending = Some(Pending {
                id,
                agent,
                prompt,
                images,
            });
            // The CLI needs the request ID for manual retries. The
            // editor keeps it with the draft, so lead with the cause.
            *notice = error.root_cause().to_string();
        }
    }
}

pub(crate) enum Entry {
    New(Box<NewSession>),
    Open(String),
    Browse,
}

pub(crate) async fn interactive(profile: &Profile, entry: Entry) -> Result<()> {
    crate::ui::ensure_interactive()?;
    let display = crate::provider::display_settings(&profile.dir)?;
    let (mut terminal, mut attached) = match entry {
        Entry::Open(id) => {
            let attached = resume::Attached::open(profile, &id, None).await?;
            (Terminal::enter(display)?, attached)
        }
        Entry::New(init) => {
            let id = init.session.clone();
            let attached = resume::Attached::open(profile, &id, Some(*init)).await?;
            (Terminal::enter(display)?, attached)
        }
        Entry::Browse => {
            let browser = resume::Browser::open(profile).await?;
            let mut terminal = Terminal::enter(display)?;
            match browser.choose(profile, &mut terminal, None).await? {
                Selection::Open(next) => (terminal, *next),
                _ => return Ok(()),
            }
        }
    };
    // Keep the request ID with its own session if a submission loses its acknowledgement.
    let mut retries = std::collections::HashMap::new();
    let last = loop {
        let session = attached.state.id.clone();
        let mut pending = retries.remove(&session);
        let Some(next) = conversation(profile, &mut terminal, &mut attached, &mut pending).await?
        else {
            break (!attached.state.turns.is_empty()).then_some(session);
        };
        if let Some(retry) = pending {
            retries.insert(session.clone(), retry);
        }
        terminal.switch(&session, &next.state.id, next.created);
        attached = next;
    };
    drop(terminal);
    if let Some(last) = last {
        writeln!(
            io::stdout().lock(),
            "Detached. Rejoin with xh attach {last}"
        )?;
    } else {
        writeln!(io::stdout().lock(), "Detached.")?;
    }
    Ok(())
}

#[derive(Default)]
struct Peer {
    connected: usize,
    steering: bool,
    provider: Option<String>,
}

async fn conversation(
    profile: &Profile,
    terminal: &mut Terminal,
    attached: &mut resume::Attached,
    pending: &mut Option<Pending>,
) -> Result<Option<resume::Attached>> {
    let resume::Attached {
        state,
        rx,
        initial,
        notice: initial_notice,
        ..
    } = attached;
    let session = state.id.clone();
    let mut peer = Peer::default();
    for frame in initial.drain(..) {
        apply_frame(state, &mut peer, terminal, frame)?;
    }
    let (catalog_tx, mut catalog_rx) = mpsc::channel(1);
    let mut catalog_tx = Some(catalog_tx);
    let mut catalog_pending = true;
    let mut notice = initial_notice.take().unwrap_or_default();
    let mut next_auth_poll: Option<tokio::time::Instant> = None;
    let mut frames = Vec::new();
    let mut focus = None;
    let mut preview = None;
    let mut preview_error = String::new();
    let mut load_meta: Option<Load> = None;
    let mut load_fut: Option<
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<Reply>> + Send>>,
    > = None;
    let mut usage_fut: Option<
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<Reply>> + Send>>,
    > = None;
    let mut auth_status_fut: Option<
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<Reply>> + Send>>,
    > = Some(fetch_auth_status(profile));
    loop {
        // Previously disabled sessions may first acquire tools through /mode.
        if let Some(ws) = terminal.workspace()
            && let Some(tx) = catalog_tx.take()
        {
            let home = profile.dir.clone();
            let ws = ws.clone();
            tokio::task::spawn_blocking(move || {
                let _ = tx.blocking_send(crate::tools::Catalog::load(&ws, &home));
            });
        }
        if terminal.focus() != focus {
            preview_error.clear();
            focus = terminal.focus();
            load_meta = None;
            load_fut = None;
            preview = focus.clone().map(|name| {
                subscribe(
                    profile,
                    Request::Observe {
                        session: session.clone(),
                        name,
                    },
                    false,
                )
            });
        }
        terminal.draw(
            state,
            peer.connected,
            if notice.is_empty() {
                &preview_error
            } else {
                &notice
            },
        )?;
        if load_fut.is_none()
            && let Some(next) = terminal.take_load(state)
        {
            let request = next.request.clone();
            let profile = profile.clone();
            load_meta = Some(next);
            load_fut = Some(Box::pin(async move { rpc(&profile, request, true).await }));
        }
        if terminal.active_auth_poll_id().is_some() {
            next_auth_poll
                .get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_millis(800));
        } else {
            next_auth_poll = None;
        }
        if !terminal.has_open_usage() {
            usage_fut = None;
        }
        let action = tokio::select! {
            count = rx.recv_many(&mut frames, 32) => {
                if count == 0 { break; }
                let reset = frames
                    .iter()
                    .any(|frame| matches!(frame, Ok(Reply::Snapshot { .. })));
                for frame in frames.drain(..) {
                    apply_frame(state, &mut peer, terminal, frame?)?;
                }
                if reset {
                    load_meta = None;
                    load_fut = None;
                }
                continue;
            }
            result=catalog_rx.recv(), if catalog_pending=>{
                catalog_pending=false;
                match result {Some(Ok(catalog))=>terminal.set_catalog(catalog),Some(Err(e))=>notice=e.to_string(),None=>()}
                continue;
            }
            item=async{preview.as_mut().unwrap().recv().await},if preview.is_some()=>{
                match item {
                    Some(Ok(Reply::Preview{snapshot,rows}))=>terminal.preview(snapshot,rows),
                    error=>{
                        preview = None;
                        preview_error = match error {
                            Some(Ok(Reply::Error { message })) => format!("Agent view unavailable · {message}"),
                            Some(Err(error)) => format!("Agent view disconnected · {error}"),
                            _ => "Agent view disconnected".into(),
                        };
                    }
                }
                continue;
            }
            result = async { load_fut.as_mut().unwrap().as_mut().await }, if load_fut.is_some() => {
                load_fut = None;
                if let Some(load) = load_meta.take() {
                    match result {
                        Ok(reply) => terminal.finish_load(&load, state, reply),
                        Err(_) => terminal.load_failed(&load),
                    }
                }
                continue;
            }
            result = async { usage_fut.as_mut().unwrap().as_mut().await }, if usage_fut.is_some() => {
                usage_fut = None;
                match result {
                    Ok(Reply::Usage { report }) => terminal.apply_usage_report(report),
                    Ok(_) => terminal.apply_usage_error("Unexpected usage response".into()),
                    Err(error) => terminal.apply_usage_error(format!("{error:#}")),
                }
                continue;
            }
            result = async { auth_status_fut.as_mut().unwrap().as_mut().await }, if auth_status_fut.is_some() => {
                auth_status_fut = None;
                if let Ok(Reply::Auth {
                    data: AuthReply::Status {
                        available_providers,
                        providers,
                        ..
                    },
                }) = result
                {
                    terminal.set_available_providers(available_providers);
                    terminal.set_auth_providers(&providers);
                }
                continue;
            }
            _ = async { tokio::time::sleep_until(next_auth_poll.unwrap()).await }, if next_auth_poll.is_some() => {
                next_auth_poll = None;
                if let Some(flow_id) = terminal.active_auth_poll_id() {
                    match rpc(profile, Request::Auth { action: AuthOp::Poll { flow_id } }, true).await {
                        Ok(Reply::Auth { data: AuthReply::Flow { flow } }) => {
                            if let Some(next) = apply_auth_flow(profile, terminal, state, &peer, *flow, &mut notice).await? {
                                return Ok(Some(next));
                            }
                        }
                        Ok(Reply::Error { message }) => {
                            terminal.close_auth();
                            notice = message;
                        }
                        Ok(_) => {
                            terminal.close_auth();
                            notice = "Unexpected auth response".into();
                        }
                        Err(error) => {
                            terminal.close_auth();
                            notice = error.to_string();
                        }
                    }
                }
                continue;
            }
            action = terminal.next_action(state, &mut notice) => action?,
        };
        let live = peer.steering
            && matches!(
                action,
                Action::Submit(_) | Action::SubmitAgent { .. } | Action::SubmitWithImages { .. }
            );
        match action {
            Action::Detach => break,
            Action::Redraw => (),
            Action::Reload => {
                let result: Result<_> = async {
                    let display = crate::provider::display_settings(&profile.dir)?;
                    let request = Request::Reload {
                        session: session.clone(),
                    };
                    ensure!(
                        matches!(rpc(profile, request, false).await?, Reply::Reloaded),
                        "Unexpected reload response"
                    );
                    Ok(display)
                }
                .await;
                match result {
                    Ok(display) => {
                        terminal.reload_display(display);
                        // Drop any stale catalog result still in flight.
                        let (tx, rx) = mpsc::channel(1);
                        catalog_tx = Some(tx);
                        catalog_rx = rx;
                        catalog_pending = true;
                        auth_status_fut = Some(fetch_auth_status(profile));
                        notice = "Reloaded settings, models and environment".into();
                    }
                    Err(error) if error.to_string() == "invalid xh message" => {
                        notice = "Server lacks /reload · finish active tasks, run 'xh server stop' and reattach".into();
                    }
                    Err(error) => notice = format!("Reload failed · {error:#}"),
                }
            }
            Action::New => {
                match resume::Attached::fresh(
                    profile,
                    terminal,
                    state,
                    peer.provider.as_deref(),
                    None,
                )
                .await
                {
                    Ok(next) => return Ok(Some(next)),
                    Err(error) => notice = format!("{error:#}"),
                }
            }
            Action::Usage(provider) => {
                notice.clear();
                terminal.open_usage(provider.clone());
                if auth_status_fut.is_none() {
                    auth_status_fut = Some(fetch_auth_status(profile));
                }
                let profile = profile.clone();
                usage_fut = Some(Box::pin(async move {
                    rpc(&profile, Request::Usage { provider }, true).await
                }));
            }
            Action::Login(arg) => match rpc(
                profile,
                Request::Auth {
                    action: AuthOp::Status,
                },
                true,
            )
            .await
            {
                Ok(Reply::Auth {
                    data:
                        AuthReply::Status {
                            active_provider,
                            available_providers,
                            providers,
                        },
                }) => {
                    terminal.set_available_providers(available_providers);
                    terminal.set_auth_providers(&providers);
                    match terminal.open_login(active_provider, providers, arg.as_deref()) {
                        Ok(None) => notice.clear(),
                        Ok(Some(AuthCommand::Start {
                            provider,
                            method,
                            domain,
                        })) => match rpc(
                            profile,
                            Request::Auth {
                                action: AuthOp::Start {
                                    provider,
                                    method,
                                    domain,
                                },
                            },
                            true,
                        )
                        .await
                        {
                            Ok(Reply::Auth {
                                data: AuthReply::Flow { flow },
                            }) => {
                                if let Some(next) = apply_auth_flow(
                                    profile,
                                    terminal,
                                    state,
                                    &peer,
                                    *flow,
                                    &mut notice,
                                )
                                .await?
                                {
                                    return Ok(Some(next));
                                }
                            }
                            Ok(_) => notice = "Unexpected auth response".into(),
                            Err(error) => notice = format!("{error:#}"),
                        },
                        Ok(Some(_)) => notice.clear(),
                        Err(msg) => notice = msg,
                    }
                }
                Ok(_) => notice = "Unexpected auth status response".into(),
                Err(error) => notice = format!("{error:#}"),
            },
            Action::Logout(provider) => match provider {
                None => match rpc(
                    profile,
                    Request::Auth {
                        action: AuthOp::Status,
                    },
                    true,
                )
                .await
                {
                    Ok(Reply::Auth {
                        data:
                            AuthReply::Status {
                                active_provider,
                                available_providers,
                                providers,
                            },
                    }) => {
                        terminal.set_available_providers(available_providers);
                        terminal.set_auth_providers(&providers);
                        if providers.iter().any(|p| p.signed_in) {
                            terminal.open_logout_picker(active_provider, providers);
                            notice.clear();
                        } else {
                            notice = "No saved subscription logins".into();
                        }
                    }
                    Ok(_) => notice = "Unexpected auth status response".into(),
                    Err(error) => notice = format!("{error:#}"),
                },
                Some(provider) => {
                    perform_logout(profile, terminal, provider, &mut notice).await;
                }
            },
            Action::Auth(command) => match command {
                AuthCommand::Start {
                    provider,
                    method,
                    domain,
                } => match rpc(
                    profile,
                    Request::Auth {
                        action: AuthOp::Start {
                            provider,
                            method,
                            domain,
                        },
                    },
                    true,
                )
                .await
                {
                    Ok(Reply::Auth {
                        data: AuthReply::Flow { flow },
                    }) => {
                        if let Some(next) =
                            apply_auth_flow(profile, terminal, state, &peer, *flow, &mut notice)
                                .await?
                        {
                            return Ok(Some(next));
                        }
                    }
                    Ok(_) => {
                        terminal.close_auth();
                        notice = "Unexpected auth response".into();
                    }
                    Err(error) => {
                        let msg = format!("{error:#}");
                        if terminal.has_open_auth() {
                            terminal.auth_feedback(&msg);
                        } else {
                            notice = msg;
                        }
                    }
                },
                AuthCommand::Input { flow_id, input } => match rpc(
                    profile,
                    Request::Auth {
                        action: AuthOp::Input { flow_id, input },
                    },
                    true,
                )
                .await
                {
                    Ok(Reply::Auth {
                        data: AuthReply::Flow { flow },
                    }) => {
                        if let Some(next) =
                            apply_auth_flow(profile, terminal, state, &peer, *flow, &mut notice)
                                .await?
                        {
                            return Ok(Some(next));
                        }
                    }
                    Ok(_) => {
                        terminal.close_auth();
                        notice = "Unexpected auth response".into();
                    }
                    Err(error) => {
                        let msg = format!("{error:#}");
                        if terminal.has_open_auth() {
                            terminal.auth_feedback(&msg);
                        } else {
                            notice = msg;
                        }
                    }
                },
                AuthCommand::Cancel { flow_id } => {
                    let _ = rpc(
                        profile,
                        Request::Auth {
                            action: AuthOp::Cancel { flow_id },
                        },
                        false,
                    )
                    .await;
                    terminal.close_auth();
                    notice = "Sign-in cancelled".into();
                }
                AuthCommand::Logout { provider } => {
                    perform_logout(profile, terminal, provider, &mut notice).await;
                }
                AuthCommand::OpenBrowser {
                    url,
                    copy_text,
                    copied_label,
                } => {
                    let copied = if copy_text.is_empty() {
                        false
                    } else {
                        crate::clipboard::copy_text(&copy_text, false).await
                    };
                    let opened = crate::ui::auth::open_browser_url(&url);
                    if copied {
                        terminal.auth_feedback(&copied_label);
                    } else if opened {
                        terminal.auth_feedback("Opened browser · waiting for verification…");
                    } else {
                        terminal.auth_feedback(
                            "Open the URL above in your browser · waiting for verification…",
                        );
                    }
                }
            },
            Action::Resume => match resume::choose(profile, terminal, Some(&session)).await {
                Ok(Selection::Open(next)) => return Ok(Some(*next)),
                Ok(Selection::Exit) => break,
                Ok(Selection::Cancel) => notice.clear(),
                Err(error) => notice = error.to_string(),
            },
            Action::Tree => {
                match rpc(
                    profile,
                    Request::Tree {
                        session: session.clone(),
                    },
                    true,
                )
                .await
                {
                    Ok(Reply::Tree { seq, nodes, active }) => {
                        terminal.open_tree(seq, nodes, active);
                        notice.clear();
                    }
                    Ok(_) => notice = "Unexpected session tree response".into(),
                    Err(error) => notice = error.to_string(),
                }
            }
            Action::Navigate(seq, target) => {
                match rpc(
                    profile,
                    Request::Navigate {
                        session: session.clone(),
                        seq,
                        target,
                    },
                    true,
                )
                .await
                {
                    Ok(Reply::Navigated { draft }) => {
                        terminal.navigated(draft);
                        load_meta = None;
                        load_fut = None;
                        notice.clear();
                    }
                    Ok(_) => notice = "Unexpected navigation response".into(),
                    Err(error) => notice = error.to_string(),
                }
            }
            Action::Agents(action) => {
                match rpc(
                    profile,
                    Request::Agents {
                        session: session.clone(),
                        action,
                    },
                    true,
                )
                .await
                {
                    Ok(Reply::Agents {
                        agents,
                        parent_waiting,
                    }) => {
                        terminal.agents(agents, parent_waiting);
                        notice.clear();
                    }
                    Ok(_) => notice = "Unexpected agent control response".into(),
                    Err(error) => notice = error.to_string(),
                }
            }
            Action::SetTools(mode) => {
                let result = async {
                    let request = Request::SetTools {
                        session: session.clone(),
                        seq: state.seq,
                        route: crate::provider::configured_route(&profile.dir)?,
                        mode,
                    };
                    let Reply::ToolsSet { workspace } = rpc(profile, request, true).await? else {
                        bail!("Unexpected tool mode response")
                    };
                    Ok::<_, anyhow::Error>(workspace)
                }
                .await;
                match result {
                    Ok(workspace) => {
                        terminal.tools_changed(workspace);
                        notice.clear();
                    }
                    Err(error) => notice = error.to_string(),
                }
            }
            Action::Select(choice) => match select_model(profile, &session, choice).await {
                Ok(choice) => {
                    terminal.select(&choice);
                    state.choice = Some(choice);
                    notice.clear();
                }
                Err(error) => notice = error.to_string(),
            },
            Action::Recall(id) => {
                let result: Result<()> = async {
                    let turn = state
                        .turns
                        .iter()
                        .find(|t| t.id == id && t.status == Status::Queued)
                        .context("Message is no longer queued")?;
                    let prompt = turn.prompt.clone();
                    terminal.recall_check(&prompt)?;
                    let operation = new_id();
                    let withdraw = || {
                        rpc(
                            profile,
                            Request::Withdraw {
                                session: session.clone(),
                                id: id.clone(),
                                operation: operation.clone(),
                            },
                            false,
                        )
                    };
                    // The same receipt can only acknowledge this exact withdrawal.
                    let reply = match withdraw().await {
                        Ok(reply) => reply,
                        Err(error) if error.downcast_ref::<std::io::Error>().is_some() => {
                            withdraw().await?
                        }
                        Err(error) => return Err(error),
                    };
                    let images = match reply {
                        Reply::Withdrawn { id: ack, images } if ack == id => images,
                        _ => bail!("Could not confirm recall"),
                    };
                    terminal.restore_recalled(&prompt, images)?;
                    Ok(())
                }
                .await;
                match result {
                    Ok(()) => notice.clear(),
                    Err(e) => notice = e.to_string(),
                }
            }
            Action::Submit(prompt) | Action::Enqueue(prompt) => {
                send_prompt(
                    profile,
                    terminal,
                    &session,
                    pending,
                    live,
                    None,
                    prompt,
                    Vec::new(),
                    &mut notice,
                )
                .await;
            }
            Action::SubmitAgent { agent, prompt } | Action::EnqueueAgent { agent, prompt } => {
                send_prompt(
                    profile,
                    terminal,
                    &session,
                    pending,
                    live,
                    Some(agent),
                    prompt,
                    Vec::new(),
                    &mut notice,
                )
                .await;
            }
            Action::PasteImage(source) => {
                let file = matches!(source, crate::clipboard::Source::File(_));
                let mut work = std::pin::pin!(source.prepare());
                // Apply the paste before later keys (including Enter) without
                // blocking live updates from another terminal or the model.
                let result = loop {
                    terminal.draw(state, peer.connected, "Preparing image…")?;
                    tokio::select! {
                        result = &mut work => break result,
                        count = rx.recv_many(&mut frames,32) => {
                            if count == 0 {return Ok(None);}
                            for frame in frames.drain(..) {apply_frame(state,&mut peer,terminal,frame?)?;}
                        }
                    }
                };
                notice = match result
                    .and_then(|(image, thumb)| terminal.paste_image(file, image, thumb))
                {
                    Ok(()) => String::new(),
                    Err(error) => error.to_string(),
                };
            }
            Action::Compact => {
                match rpc(
                    profile,
                    Request::Compact {
                        session: session.clone(),
                    },
                    true,
                )
                .await
                {
                    Ok(Reply::Compaction { state, .. }) => {
                        terminal.compaction(state);
                        notice.clear();
                    }
                    Ok(_) => notice = "Unexpected compaction response".into(),
                    Err(error) => notice = error.to_string(),
                }
            }
            Action::SubmitWithImages { prompt, images }
            | Action::EnqueueWithImages { prompt, images } => {
                send_prompt(
                    profile,
                    terminal,
                    &session,
                    pending,
                    live,
                    None,
                    prompt,
                    images,
                    &mut notice,
                )
                .await;
            }
            Action::Stats => {
                let result = async {
                    let turn = state.running().context("No running turn")?;
                    let request = Request::Get {
                        session: session.clone(),
                        id: turn.id.clone(),
                    };
                    let Reply::Turn { turn, .. } = rpc(profile, request, true).await? else {
                        bail!("Unexpected statistics response")
                    };
                    let stats = turn.stats.context("Running turn statistics unavailable")?;
                    Ok::<_, anyhow::Error>(crate::ui::stats_summary(&stats))
                }
                .await;
                match result {
                    Ok(summary) => {
                        terminal.show_stats(&summary);
                        notice.clear();
                    }
                    Err(error) => notice = error.to_string(),
                }
            }
            Action::Cancel => {
                if terminal.is_compacting() {
                    match rpc(
                        profile,
                        Request::CancelCompaction {
                            session: session.clone(),
                        },
                        true,
                    )
                    .await
                    {
                        Ok(Reply::Compaction { state, .. }) => {
                            terminal.compaction(state);
                            notice.clear();
                        }
                        Ok(_) => notice = "Unexpected compaction cancellation response".into(),
                        Err(error) => notice = error.to_string(),
                    }
                } else if let Some(turn) = state.running() {
                    let req = Request::Cancel {
                        session: session.clone(),
                        id: turn.id.clone(),
                    };
                    notice = match rpc(profile, req, true).await {
                        // The shared transcript already shows the result to every client.
                        Ok(Reply::Turn { .. }) => String::new(),
                        Ok(_) => "Unexpected reply".into(),
                        Err(error) => format!("{error:#}"),
                    };
                } else {
                    notice = "No running turn".into();
                }
            }
        }
    }
    Ok(None)
}

fn fetch_auth_status(
    profile: &Profile,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Reply>> + Send>> {
    let profile = profile.clone();
    Box::pin(async move {
        rpc(
            &profile,
            Request::Auth {
                action: AuthOp::Status,
            },
            false,
        )
        .await
    })
}

async fn refresh_auth_status(profile: &Profile, terminal: &mut Terminal) {
    if let Ok(Reply::Auth {
        data:
            AuthReply::Status {
                available_providers,
                providers,
                ..
            },
    }) = rpc(
        profile,
        Request::Auth {
            action: AuthOp::Status,
        },
        false,
    )
    .await
    {
        terminal.set_available_providers(available_providers);
        terminal.set_auth_providers(&providers);
    }
}

async fn perform_logout(
    profile: &Profile,
    terminal: &mut Terminal,
    provider: String,
    notice: &mut String,
) {
    match rpc(
        profile,
        Request::Auth {
            action: AuthOp::Logout { provider },
        },
        true,
    )
    .await
    {
        Ok(Reply::Auth {
            data:
                AuthReply::LoggedOut {
                    provider,
                    removed,
                    revoked,
                    available_providers,
                    ..
                },
        }) => {
            terminal.set_available_providers(available_providers);
            terminal.mark_auth_signed_in(&provider, false);
            refresh_auth_status(profile, terminal).await;
            *notice = if removed && revoked {
                format!("Signed out of {provider} · token revoked")
            } else if removed {
                format!("Signed out of {provider}")
            } else {
                format!("No saved login for {provider}")
            };
        }
        Ok(_) => *notice = "Unexpected logout response".into(),
        Err(error) => *notice = format!("{error:#}"),
    }
}

async fn apply_auth_flow(
    profile: &Profile,
    terminal: &mut Terminal,
    state: &Snapshot,
    peer: &Peer,
    flow: AuthFlowView,
    notice: &mut String,
) -> Result<Option<resume::Attached>> {
    if flow.phase == AuthFlowPhase::Completed {
        terminal.close_auth();
        if !flow.available_providers.is_empty() {
            terminal.set_available_providers(flow.available_providers.clone());
        }
        terminal.mark_auth_signed_in(&flow.provider, true);
        refresh_auth_status(profile, terminal).await;
        let completed_msg = match flow.account.as_deref().filter(|a| !a.is_empty()) {
            Some(acc) => format!("Signed in to {} ({acc})", flow.provider_name),
            None => format!("Signed in to {}", flow.provider_name),
        };
        if peer.provider.is_none()
            && state.turns.is_empty()
            && let Some(new_prov) = flow.active_provider.as_deref()
            && let Ok(mut next) =
                resume::Attached::upgrade_unbound(profile, terminal, Some(new_prov)).await
        {
            next.notice = Some(completed_msg);
            return Ok(Some(next));
        }
        if peer
            .provider
            .as_deref()
            .is_some_and(|current| current != flow.provider)
        {
            *notice = format!("{completed_msg} · use /model to switch");
        } else {
            *notice = completed_msg;
        }
        return Ok(None);
    }
    let auto_open_url = terminal.apply_auth_flow(flow);
    if let Some(url) = auto_open_url
        && !crate::ui::auth::browser_disabled_by_env()
    {
        let opened = crate::ui::auth::open_browser_url(&url);
        let copied = crate::clipboard::copy_text(&url, false).await;
        if opened && copied {
            terminal.auth_feedback("Opened browser & copied URL · waiting for verification…");
        } else if opened {
            terminal.auth_feedback("Opened browser · waiting for verification…");
        } else if copied {
            terminal.auth_feedback("Copied authorization URL · open in browser to continue…");
        }
    }
    notice.clear();
    Ok(None)
}

fn apply_frame(
    state: &mut Snapshot,
    peer: &mut Peer,
    terminal: &mut Terminal,
    frame: Reply,
) -> Result<()> {
    match frame {
        Reply::Snapshot { session } => {
            *state = session;
            terminal.snapshot_reset(state);
        }
        Reply::Agents {
            agents,
            parent_waiting,
        } => terminal.agents(agents, parent_waiting),
        Reply::Details { reset, rows, .. } => terminal.details(reset, rows),
        Reply::Event { event, .. } => {
            state.apply(&event)?;
            match event.change {
                Change::Selected { choice } => {
                    if let Some(provider) = &choice.provider {
                        peer.provider = Some(provider.clone());
                    }
                    terminal.select(&choice);
                }
                Change::ToolsChanged { workspace } => terminal.tools_changed(workspace),
                Change::Started { .. } => {
                    terminal.set_main_started_at(crate::store::feed::now_ms());
                }
                Change::Finished { .. } if state.running().is_none() => {
                    terminal.set_main_started_at(None);
                }
                _ => (),
            }
        }
        Reply::Ready {
            provider,
            providers,
            connected: count,
            steering,
            model,
            models,
            effort,
            workspace,
            directory,
            compaction,
            running_started_at_ms,
            views,
            ..
        } => {
            *peer = Peer {
                connected: count,
                steering,
                provider: provider.clone(),
            };
            terminal.set_providers(providers, provider);
            terminal.compaction(compaction);
            terminal.retry(None);
            terminal.set_main_started_at(running_started_at_ms);
            terminal.set_session(model, effort, models, workspace, directory, views);
        }
        Reply::Presence {
            connected: count, ..
        } => peer.connected = count,
        Reply::Compaction { state, .. } => terminal.compaction(state),
        Reply::Retry { state, .. } => terminal.retry(state),
        _ => bail!("unexpected live event"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint_exists(profile: &Profile) -> bool {
        profile.dir.join("server.json").exists()
    }

    #[tokio::test]
    async fn worker_preview_reconnects_and_keeps_explicit_errors() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile {
            dir: tmp.path().join("private"),
        };
        profile.prepare(true)?;
        let listener = transport::Listener::bind(&profile).await?;
        let mut rx = subscribe(
            &profile,
            Request::Observe {
                session: "s".into(),
                name: "worker".into(),
            },
            false,
        );
        let check = async {
            for seq in [1, 2] {
                let mut io = listener.accept().await?;
                let request = io.read_request().await?;
                assert!(
                    matches!(request, Request::Observe { session, name } if session == "s" && name == "worker")
                );
                let fresh = Reply::Preview {
                    snapshot: Snapshot {
                        id: "w".into(),
                        title: String::new(),
                        turns: Vec::new(),
                        seq,
                        choice: None,
                    },
                    rows: vec![],
                };
                io.send_reply(&fresh).await?;
                assert!(
                    matches!(rx.recv().await, Some(Ok(Reply::Preview { snapshot, .. })) if snapshot.seq == seq)
                );
                if seq == 2 {
                    io.send_reply(&Reply::Error {
                        message: "agent is not open".into(),
                    })
                    .await?;
                }
            }
            assert!(
                matches!(rx.recv().await, Some(Ok(Reply::Error { message })) if message == "agent is not open")
            );
            assert!(rx.recv().await.is_none());
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), check).await??;
        Ok(())
    }

    const SESSION: &str = "s";

    fn reply(value: serde_json::Value) -> Reply {
        serde_json::from_value(value).unwrap()
    }

    fn snapshot(seq: u64) -> Reply {
        reply(serde_json::json!({
            "type": "snapshot",
            "session": {"id": SESSION, "title": "", "seq": seq, "turns": []}
        }))
    }

    fn ready(seq: u64) -> Reply {
        reply(serde_json::json!({
            "type": "ready",
            "protocol": crate::protocol::SERVICE_PROTOCOL,
            "providers": [],
            "session": SESSION,
            "seq": seq,
            "connected": 0
        }))
    }

    fn delta(seq: u64) -> Reply {
        reply(serde_json::json!({
            "type": "event",
            "session": SESSION,
            "event": {"seq": seq, "kind": "delta", "id": "t", "text": ""}
        }))
    }

    fn start() -> NewSession {
        serde_json::from_value(serde_json::json!({"session": SESSION, "title": "t"})).unwrap()
    }

    async fn fixture() -> Result<(tempfile::TempDir, Profile, transport::Listener)> {
        let tmp = tempfile::tempdir()?;
        let profile = Profile {
            dir: tmp.path().join("private"),
        };
        profile.prepare(true)?;
        let listener = transport::Listener::bind(&profile).await?;
        Ok((tmp, profile, listener))
    }

    async fn accept(listener: &transport::Listener) -> Result<(transport::TestSocket, Request)> {
        let mut io = listener.accept().await?;
        let request = io.read_request().await?;
        Ok((io, request))
    }

    async fn frames(mut rx: mpsc::Receiver<Result<Reply>>) -> Result<Vec<Reply>> {
        let mut out = Vec::new();
        while let Some(frame) = rx.recv().await {
            out.push(frame?);
        }
        Ok(out)
    }

    #[tokio::test]
    async fn follow_retries_timeout_and_reconnect_from_cursor() -> Result<()> {
        let (_tmp, profile, listener) = fixture().await?;
        let rx = watch(&profile, SESSION, Some(5), false, None);
        let check = async {
            let (slow, request) = accept(&listener).await?;
            assert!(matches!(request, Request::Watch { after: Some(5), .. }));
            let (mut io, request) = accept(&listener).await?;
            assert!(matches!(request, Request::Watch { after: Some(5), .. }));
            for reply in [snapshot(5), ready(5), delta(6)] {
                io.send_reply(&reply).await?;
            }
            drop((io, slow));
            let (mut io, request) = accept(&listener).await?;
            assert!(matches!(request, Request::Watch { after: Some(6), .. }));
            for reply in [snapshot(6), ready(6), delta(7), Reply::Closing] {
                io.send_reply(&reply).await?;
            }
            let seqs = frames(rx)
                .await?
                .iter()
                .filter_map(|frame| match frame {
                    Reply::Event { event, .. } => Some(event.seq),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(seqs, vec![6, 7]);
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), check).await??;
        Ok(())
    }

    #[tokio::test]
    async fn follow_stops_after_bounded_retries() -> Result<()> {
        let (_tmp, profile, listener) = fixture().await?;
        let rx = watch(&profile, SESSION, None, false, None);
        let check = async {
            for _ in 0..4 {
                let (io, request) = accept(&listener).await?;
                assert!(matches!(request, Request::Watch { after: None, .. }));
                drop(io);
            }
            let error = frames(rx).await.unwrap_err();
            assert_eq!(error.to_string(), "xh connection closed");
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), check).await??;
        Ok(())
    }

    #[tokio::test]
    async fn follow_sends_start_once_then_reattaches_with_watch() -> Result<()> {
        let (_tmp, profile, listener) = fixture().await?;
        let rx = watch(&profile, SESSION, None, false, Some(start()));
        let check = async {
            let (io, request) = accept(&listener).await?;
            assert!(matches!(request, Request::Start(init) if init.session == SESSION));
            drop(io);
            let (mut io, request) = accept(&listener).await?;
            assert!(matches!(request, Request::Watch { after: None, .. }));
            for reply in [snapshot(0), ready(0), Reply::Closing] {
                io.send_reply(&reply).await?;
            }
            assert!(matches!(
                frames(rx).await?.as_slice(),
                [Reply::Snapshot { .. }, Reply::Ready { .. }]
            ));
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), check).await??;
        Ok(())
    }

    #[tokio::test]
    async fn follow_retries_refused_endpoint_then_recovers() -> Result<()> {
        let (_tmp, profile, listener) = fixture().await?;
        let rx = watch(&profile, SESSION, None, false, None);
        let check = async {
            let (mut io, _) = accept(&listener).await?;
            for reply in [snapshot(0), ready(0)] {
                io.send_reply(&reply).await?;
            }
            drop((io, listener));
            assert!(
                !endpoint_exists(&profile),
                "listener drop must remove server.json"
            );
            sleep(Duration::from_millis(450)).await;
            let listener = transport::Listener::bind(&profile).await?;
            assert!(
                endpoint_exists(&profile),
                "listener bind must publish server.json"
            );
            let (mut io, request) = accept(&listener).await?;
            assert!(matches!(request, Request::Watch { after: Some(0), .. }));
            for reply in [snapshot(0), ready(0), Reply::Closing] {
                io.send_reply(&reply).await?;
            }
            assert_eq!(frames(rx).await?.len(), 4);
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), check).await??;
        Ok(())
    }

    #[tokio::test]
    async fn follow_reconnects_after_listener_replacement() -> Result<()> {
        let (_tmp, profile, listener) = fixture().await?;
        let rx = watch(&profile, SESSION, None, false, None);
        let check = async {
            let (mut io, _) = accept(&listener).await?;
            for reply in [snapshot(0), ready(0)] {
                io.send_reply(&reply).await?;
            }
            drop((io, listener));
            assert!(
                !endpoint_exists(&profile),
                "listener drop must remove server.json"
            );
            let listener = transport::Listener::bind(&profile).await?;
            assert!(
                endpoint_exists(&profile),
                "listener bind must publish server.json"
            );
            let (mut io, request) = accept(&listener).await?;
            assert!(matches!(request, Request::Watch { after: Some(0), .. }));
            for reply in [snapshot(0), ready(0), delta(1), Reply::Closing] {
                io.send_reply(&reply).await?;
            }
            let seqs = frames(rx)
                .await?
                .iter()
                .filter_map(|frame| match frame {
                    Reply::Event { event, .. } => Some(event.seq),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(seqs, vec![1]);
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), check).await??;
        Ok(())
    }

    #[tokio::test]
    async fn follow_returns_start_failure_without_switching_to_watch() -> Result<()> {
        let (_tmp, profile, listener) = fixture().await?;
        let invalid = serde_json::from_value(serde_json::json!({"session": SESSION, "title": ""}))?;
        let rx = watch(&profile, SESSION, None, false, Some(invalid));
        let error = frames(rx).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "title must be one line of 1 to 256 bytes"
        );
        assert!(
            timeout(Duration::from_millis(250), listener.accept())
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn follow_protocol_errors_are_not_retried() -> Result<()> {
        let (_tmp, profile, listener) = fixture().await?;
        let rx = watch(&profile, SESSION, None, false, None);
        let check = async {
            let (mut io, _) = accept(&listener).await?;
            io.send_reply(&Reply::Error {
                message: "denied".into(),
            })
            .await?;
            let error = frames(rx).await.unwrap_err();
            assert_eq!(error.to_string(), "denied");
            assert!(
                timeout(Duration::from_millis(250), listener.accept())
                    .await
                    .is_err()
            );
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), check).await??;
        Ok(())
    }
}
