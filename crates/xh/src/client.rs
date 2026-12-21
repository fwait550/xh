mod resume;
use crate::{
    new_id,
    protocol::{
        Change, Choice, ImageData, NewSession, Reply, Request, Snapshot, Status, Turn, safe_text,
    },
    transport::{self, Connection, Profile, rpc},
    ui::{Action, Terminal},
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

const RESTART_SERVER: &str =
    "Older xh server · save drafts, detach, run xh server stop, then reopen xh";

// A pre-upgrade service cannot decode the edit mode or a live mode change.
// Never retry a state-changing request after an ambiguous transport error.
async fn tools_rpc(profile: &Profile, request: Request) -> Result<Reply> {
    match rpc(profile, request, true).await {
        Err(error) if error.to_string() == "invalid xh message" => bail!(RESTART_SERVER),
        result => result,
    }
}

pub(crate) async fn create(profile: &Profile, start: NewSession) -> Result<String> {
    let session = start.session.clone();
    let Reply::Created { session: id } = tools_rpc(profile, Request::Create(start)).await? else {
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
) -> Result<Turn> {
    submit_images(profile, session, id, prompt, Vec::new()).await
}

async fn submit_images(
    profile: &Profile,
    session: &str,
    id: &str,
    prompt: String,
    images: Vec<ImageData>,
) -> Result<Turn> {
    let request = Request::Submit {
        route: Some(crate::provider::configured_route(&profile.dir)?),
        session: session.into(),
        id: id.into(),
        prompt,
        images,
    };
    let Reply::Turn { turn, .. } = rpc(profile, request, true)
        .await
        .with_context(|| format!("session {session}, request {id}"))?
    else {
        bail!("expected a turn")
    };
    Ok(turn)
}

async fn connect(
    profile: &Profile,
    session: &str,
    after: Option<u64>,
    interactive: bool,
) -> Result<Connection> {
    let request = Request::Watch {
        interactive,
        session: session.into(),
        after,
    };
    transport::open(profile, &request, true)
        .await?
        .context("server unavailable")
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
    let mut details = interactive;
    loop {
        // A retry can only reattach. It must never create a replacement chat.
        let opening = start.is_some();
        let mut conn = if let Some(init) = start.take() {
            transport::open(&profile, &Request::Start(init), true)
                .await?
                .context("server unavailable")?
        } else {
            connect(&profile, &session, cursor, details).await?
        };
        let mut ready = false;
        loop {
            let result = if ready {
                transport::read_reply(&mut conn).await
            } else {
                timeout(Duration::from_secs(10), transport::read_reply(&mut conn))
                    .await
                    .context("session did not respond")?
            };
            let frame = match result {
                Ok(reply) => reply,
                Err(error) => {
                    if cursor.is_none() || attempts >= 3 {
                        return Err(error);
                    }
                    attempts += 1;
                    details = interactive;
                    sleep(Duration::from_millis(100 * attempts)).await;
                    break;
                }
            };
            match &frame {
                Reply::Agents { .. } if interactive => (),
                Reply::Error { message } if opening && message == "invalid xh message" => {
                    bail!(RESTART_SERVER)
                }
                // A service from before the upgrade rejects the interactive field.
                // Retry only this read-only subscription, never a submission.
                Reply::Error { message }
                    if !ready && details && message == "invalid xh message" =>
                {
                    details = false;
                    break;
                }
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
                    session: id, seq, ..
                } if id == &session => {
                    ensure!(cursor == Some(*seq), "incomplete session history");
                    ready = true;
                    attempts = 0;
                }
                Reply::Presence { session: id, .. }
                | Reply::Details { session: id, .. }
                | Reply::Compaction { session: id, .. }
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
                        writeln!(out, "[tools {}]", workspace.mode.label())?
                    }
                    Change::Selected { choice } => writeln!(
                        out,
                        "[model {} · {}]",
                        safe_text(&choice.model),
                        safe_text(choice.effort.as_deref().unwrap_or("default"))
                    )?,
                    Change::Guided { .. } => (),
                    Change::Queued { prompt, .. } => writeln!(out, "\n> {}", safe_text(&prompt))?,
                    Change::Withdrawn { id, .. } => writeln!(out, "[{id} recalled]")?,
                    Change::Started { id } => writeln!(out, "[{id} running]")?,
                    Change::Usage { .. } => (),
                    Change::Tool { ref step, .. } if step.is_worker() => (),
                    Change::Tool { step, .. } => writeln!(out, "[{step}]")?,
                    Change::Delta { text, .. } => write!(out, "{}", safe_text(&text))?,
                    Change::Finished { id, status, error } => {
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
            let mut conn = transport::open(&profile, &request, launch)
                .await?
                .context("service unavailable")?;
            loop {
                let reply = transport::read_reply(&mut conn).await?;
                if tx.send(Ok(reply)).await.is_err() {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        };
        tokio::select! {_ = tx.closed()=>(), result=follow=>if let Err(e)=result {let _=tx.send(Err(e)).await;}}
    });
    rx
}

#[derive(Clone, PartialEq, Eq)]
struct Pending {
    id: String,
    prompt: String,
    images: Vec<ImageData>,
}

pub(crate) enum Entry {
    New(NewSession),
    Open(String),
    Browse,
}

pub(crate) async fn interactive(profile: &Profile, entry: Entry) -> Result<()> {
    let mut terminal = Terminal::enter(crate::provider::display_settings(&profile.dir)?)?;
    let mut attached = match entry {
        Entry::Open(id) => resume::Attached::open(profile, &id, None).await?,
        Entry::New(init) => {
            let id = init.session.clone();
            resume::Attached::open(profile, &id, Some(init)).await?
        }
        Entry::Browse => match resume::choose(profile, &mut terminal, None).await? {
            Selection::Open(next) => next,
            _ => return Ok(()),
        },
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
    large_images: bool,
}

impl Peer {
    fn accepts_images(&self, images: &[ImageData]) -> bool {
        // Servers predating the larger frames close the socket before they
        // can report the previous aggregate limit. Keep small pastes working.
        const LEGACY_TOTAL: usize = 1024 * 1024;
        self.large_images || images.iter().map(ImageData::byte_len).sum::<usize>() <= LEGACY_TOTAL
    }
}

async fn conversation(
    profile: &Profile,
    terminal: &mut Terminal,
    attached: &mut resume::Attached,
    pending: &mut Option<Pending>,
) -> Result<Option<resume::Attached>> {
    let resume::Attached {
        state, rx, initial, ..
    } = attached;
    let session = state.id.clone();
    let mut peer = Peer::default();
    for frame in initial.drain(..) {
        apply_frame(state, &mut peer, terminal, frame)?;
    }
    let (catalog_tx, mut catalog_rx) = mpsc::channel(1);
    let mut catalog_tx = Some(catalog_tx);
    let mut catalog_pending = true;
    let mut notice = String::new();
    let mut frames = Vec::new();
    let mut focus = None;
    let mut preview = None;
    loop {
        // Previously disabled sessions may first acquire tools through /tools.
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
            focus = terminal.focus();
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
        terminal.draw(state, peer.connected, &notice)?;
        let action = tokio::select! {
            count = rx.recv_many(&mut frames, 32) => {
                if count == 0 { break; }
                for frame in frames.drain(..) {
                    apply_frame(state, &mut peer, terminal, frame?)?;
                }
                continue;
            }
            result=catalog_rx.recv(), if catalog_pending=>{
                catalog_pending=false;
                match result {Some(Ok(catalog))=>terminal.set_catalog(catalog),Some(Err(e))=>notice=e.to_string(),None=>()}
                continue;
            }
            item=async{preview.as_mut().unwrap().recv().await},if preview.is_some()=>{
                match item{
                    Some(Ok(Reply::Preview{snapshot,rows}))=>terminal.preview(snapshot,rows),
                    _=>{preview=None;notice="Agent view disconnected".into();}
                }
                continue;
            }
            action = terminal.next_action(state) => action?,
        };
        let live = peer.steering && matches!(action, Action::Submit(_));
        match action {
            Action::Detach => break,
            Action::Redraw => (),
            Action::New => match resume::Attached::fresh(profile, terminal, state).await {
                Ok(next) => return Ok(Some(next)),
                Err(error) => notice = format!("{error:#}"),
            },
            Action::Resume => match resume::choose(profile, terminal, Some(&session)).await {
                Ok(Selection::Open(next)) => return Ok(Some(next)),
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
                    let Reply::ToolsSet { workspace } = tools_rpc(profile, request).await? else {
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
                let id = pending
                    .take()
                    .filter(|previous| previous.prompt == prompt && previous.images.is_empty())
                    .map_or_else(new_id, |previous| previous.id);
                let result = if live {
                    async {
                        let req = Request::Steer {
                            session: session.clone(),
                            id: id.clone(),
                            prompt: prompt.clone(),
                            route: Some(crate::provider::configured_route(&profile.dir)?),
                        };
                        let ack = rpc(profile, req, true).await?;
                        ensure!(
                            matches!(ack,Reply::Accepted{id:actual} if actual==id),
                            "Missing input acknowledgement"
                        );
                        Ok(())
                    }
                    .await
                } else {
                    submit_images(profile, &session, &id, prompt.clone(), Vec::new())
                        .await
                        .map(|_| ())
                };
                match result {
                    Ok(_) => notice.clear(),
                    Err(error) => {
                        terminal.restore_draft(prompt.clone(), Vec::new());
                        *pending = Some(Pending {
                            id,
                            prompt,
                            images: Vec::new(),
                        });
                        // The CLI needs the request ID for manual retries. The
                        // editor keeps it with the draft, so lead with the cause.
                        notice = error.root_cause().to_string();
                    }
                }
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
            Action::SubmitWithImages { prompt, images } => {
                if !peer.accepts_images(&images) {
                    terminal.restore_draft(prompt, images);
                    notice = RESTART_SERVER.into();
                    continue;
                }
                let id = pending
                    .take()
                    .filter(|previous| previous.prompt == prompt && previous.images == images)
                    .map_or_else(new_id, |previous| previous.id);
                match submit_images(profile, &session, &id, prompt.clone(), images.clone()).await {
                    Ok(_) => notice.clear(),
                    Err(error) => {
                        terminal.restore_draft(prompt.clone(), images.clone());
                        *pending = Some(Pending { id, prompt, images });
                        notice = error.root_cause().to_string();
                    }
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

fn apply_frame(
    state: &mut Snapshot,
    peer: &mut Peer,
    terminal: &mut Terminal,
    frame: Reply,
) -> Result<()> {
    match frame {
        Reply::Snapshot { session } => *state = session,
        Reply::Agents {
            agents,
            parent_waiting,
        } => terminal.agents(agents, parent_waiting),
        Reply::Details { reset, rows, .. } => terminal.details(reset, rows),
        Reply::Event { event, .. } => {
            state.apply(&event)?;
            match event.change {
                Change::Selected { choice } => terminal.select(&choice),
                Change::ToolsChanged { workspace } => terminal.tools_changed(workspace),
                _ => (),
            }
        }
        Reply::Ready {
            connected: count,
            steering,
            large_images,
            model,
            models,
            effort,
            workspace,
            directory,
            compaction,
            views,
            ..
        } => {
            *peer = Peer {
                connected: count,
                steering,
                large_images,
            };
            terminal.compaction(compaction);
            terminal.set_session(model, effort, models, workspace, directory, views);
        }
        Reply::Presence {
            connected: count, ..
        } => peer.connected = count,
        Reply::Compaction { state, .. } => terminal.compaction(state),
        _ => bail!("unexpected live event"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_service_cannot_receive_large_attachment_frames() {
        let mut peer = Peer::default();
        let image = ImageData::from_parts("image/png".into(), &vec![0; 512 * 1024]);
        let images = vec![image; 3];
        assert!(peer.accepts_images(&images[..2]));
        assert!(!peer.accepts_images(&images));
        peer.large_images = true;
        assert!(peer.accepts_images(&images));
    }
}
