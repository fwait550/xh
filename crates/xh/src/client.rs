use crate::{
    protocol::{Change, Reply, Request, Turn, safe_text},
    transport::{self, Connection, Profile, rpc},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::{self, Write},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

pub(crate) async fn submit(
    profile: &Profile,
    session: &str,
    id: &str,
    prompt: String,
) -> Result<Turn> {
    let request = Request::Submit {
        session: session.into(),
        id: id.into(),
        prompt,
    };
    let Reply::Turn { turn, .. } = rpc(profile, request, true)
        .await
        .with_context(|| format!("session {session}, request {id}"))?
    else {
        bail!("expected a turn")
    };
    Ok(turn)
}

async fn connect(profile: &Profile, session: &str, after: Option<u64>) -> Result<Connection> {
    let request = Request::Watch {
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
    tx: &mpsc::Sender<Result<Reply>>,
) -> Result<()> {
    let mut attempts = 0;
    loop {
        let mut conn = connect(&profile, &session, cursor).await?;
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
                    sleep(Duration::from_millis(100 * attempts)).await;
                    break;
                }
            };
            match &frame {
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
                Reply::Presence { session: id, .. } if id == &session => (),
                _ => bail!("unexpected session response"),
            }
            if tx.send(Ok(frame)).await.is_err() {
                return Ok(());
            }
        }
    }
}

fn watch(profile: &Profile, session: &str, after: Option<u64>) -> mpsc::Receiver<Result<Reply>> {
    let (tx, rx) = mpsc::channel(32);
    let profile = profile.clone();
    let session = session.to_owned();
    tokio::spawn(async move {
        tokio::select! {
            _ = tx.closed() => (),
            result = follow(profile, session, after, &tx) => if let Err(err) = result {
                let _ = tx.send(Err(err)).await;
            },
        }
    });
    rx
}

pub(crate) async fn wait_for_turn(profile: &Profile, session: &str, id: &str) -> Result<Turn> {
    let mut rx = watch(profile, session, None);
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
    json: bool,
) -> Result<()> {
    let mut rx = watch(profile, &session, after);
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
                        writeln!(
                            out,
                            "[{}] > {}\n{}",
                            turn.status,
                            safe_text(&turn.prompt),
                            safe_text(&turn.output)
                        )?;
                    }
                }
                Reply::Event { event, .. } => match event.change {
                    Change::Queued { prompt, .. } => writeln!(out, "\n> {}", safe_text(&prompt))?,
                    Change::Started { id } => writeln!(out, "[{id} running]")?,
                    Change::Delta { text, .. } => write!(out, "{}", safe_text(&text))?,
                    Change::Finished { id, status } => writeln!(out, "\n[{id} {status}]")?,
                },
                Reply::Ready { connected, .. } | Reply::Presence { connected, .. } => {
                    writeln!(out, "[{connected} connected]")?
                }
                _ => (),
            }
        }
        out.flush()?;
    }
    Ok(())
}
