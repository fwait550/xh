//! Keep the current subscription until the replacement has a snapshot and ready frame.
use super::{Profile, Reply, Request, Terminal, rpc, subscribe, watch};
use crate::{
    protocol::Snapshot,
    ui::{Pick, Picker},
};
use anyhow::{Context, Result, bail};
use tokio::sync::mpsc;

pub(super) struct Attached {
    pub state: Snapshot,
    pub created: bool,
    pub rx: mpsc::Receiver<Result<Reply>>,
    pub initial: Vec<Reply>,
}
impl Attached {
    pub async fn fresh(profile: &Profile, terminal: &Terminal, current: &Snapshot) -> Result<Self> {
        // Carry the exact workspace identity, including permissions, across /resume.
        // Directory metadata alone never enables tools.
        let workspace = terminal.workspace().cloned();
        let mut directory = terminal.directory().map(ToOwned::to_owned);
        if workspace.is_none() && directory.is_none() {
            // Older services sent the directory only in the session list.
            let Reply::Sessions { sessions } = rpc(profile, Request::List, true).await? else {
                bail!("missing session list")
            };
            directory = sessions
                .into_iter()
                .find(|s| s.id == current.id)
                .and_then(|s| s.directory)
                .or_else(|| std::env::current_dir().ok());
        }
        let route = crate::provider::expected_route(&profile.dir)?;
        let id = super::create(
            profile,
            crate::protocol::DEFAULT_TITLE.to_owned(),
            route,
            workspace,
            directory,
        )
        .await?;
        let recover = || format!("Session {id} created. Use /resume to open it");
        if let Some(choice) = current.choice.clone() {
            super::select_model(profile, &id, choice)
                .await
                .with_context(recover)?;
        }
        let mut next = Self::open(profile, &id).await.with_context(recover)?;
        next.created = true;
        Ok(next)
    }

    pub async fn open(profile: &Profile, id: &str) -> Result<Self> {
        let mut rx = watch(profile, id, None, true);
        let Reply::Snapshot { session: state } = rx.recv().await.context("session closed")?? else {
            bail!("missing initial snapshot")
        };
        let mut initial = Vec::new();
        loop {
            let frame = rx.recv().await.context("session closed before ready")??;
            let ready = matches!(frame, Reply::Ready { .. });
            initial.push(frame);
            if ready {
                return Ok(Self {
                    rx,
                    state,
                    initial,
                    created: false,
                });
            }
        }
    }
}

pub(super) enum Selection {
    Cancel,
    Exit,
    Open(Attached),
}

pub(super) async fn choose(
    profile: &Profile,
    terminal: &mut Terminal,
    current: Option<&str>,
) -> Result<Selection> {
    let mut updates = subscribe(profile, Request::Browse, true);
    let mut rows = updates.recv().await.context("session browser closed")??;
    // A new session has a project but no entry in history yet.
    let mut cwd = terminal
        .workspace()
        .map(|ws| ws.root.clone())
        .or_else(|| terminal.directory().map(ToOwned::to_owned))
        .or_else(|| std::env::current_dir().ok());
    let legacy = matches!(&rows,Reply::Error{message} if message=="invalid xh message");
    if legacy {
        rows = rpc(profile, Request::List, true).await?;
        cwd = None;
    }
    let Reply::Sessions { sessions } = rows else {
        return Err(browser_error(rows));
    };
    let mut picker = Picker::new(sessions, current, cwd);
    if legacy {
        picker.notice =
            "Older service · restart xh for folder filtering, live updates and deletion".into();
    }
    loop {
        terminal.draw_picker(&picker)?;
        let pick = tokio::select! {
            update=updates.recv(),if !legacy=>{
                match update.context("session browser closed")?? {
                    Reply::Sessions{sessions}=>picker.refresh(sessions),
                    other=>return Err(browser_error(other)),
                }
                continue;
            }
            action=terminal.picker_event(&mut picker)=>action?,
        };
        match pick {
            Pick::Ignore | Pick::Redraw => (),
            Pick::Cancel => return Ok(Selection::Cancel),
            Pick::Exit => return Ok(Selection::Exit),
            Pick::Open(id) if current == Some(id.as_str()) => return Ok(Selection::Cancel),
            Pick::Open(id) => match Attached::open(profile, &id).await {
                Ok(next) => return Ok(Selection::Open(next)),
                Err(e) => picker.notice = e.to_string(),
            },
            Pick::Delete(_, _) if legacy => {
                picker.notice = "Restart the older service to enable deletion".into()
            }
            Pick::Delete(session, seq) => {
                let result = rpc(
                    profile,
                    Request::Delete {
                        session: session.clone(),
                        seq,
                    },
                    false,
                )
                .await;
                match result {
                    Ok(Reply::Deleted { session: id }) if id == session => {
                        terminal.forget(&id);
                        picker.removed(&id);
                    }
                    Err(e) => picker.notice = e.to_string(),
                    _ => picker.notice = "Deletion not confirmed. Check the session list.".into(),
                }
            }
        }
    }
}
fn browser_error(reply: Reply) -> anyhow::Error {
    match reply {
        Reply::Error { message } => anyhow::anyhow!(message),
        _ => anyhow::anyhow!("unexpected session list response"),
    }
}
